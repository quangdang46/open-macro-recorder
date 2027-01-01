//! Glue for the batch-4 edit dialogs — COMMENT, RUN CSHARP, GOTO,
//! IF CLIPBOARD EQUALS, IF ITERATION EQUALS, IF MESSAGE, LABEL,
//! MESSAGE BOX, PLAY MACRO, RAS/DIAL-UP, REPEAT, SHUTDOWN and
//! OPEN URL/WEBSITE — ports of `EditForms/{EditCommentForm,
//! EditCSharpForm,EditGotoForm,EditIfClipForm,EditIfCurIterForm,
//! EditIfMessageForm,EditLabelForm,EditMessageBoxForm,EditPlayMacroForm,
//! EditRasForm,EditRepeatForm,EditShutdownForm,EditURLForm}.cs`.
//!
//! Structure mirrors `dialogs_edit1.rs`/`dialogs_edit2.rs`:
//! plain-Rust `*Draft` structs mapping 1:1 onto the `.slint` in-out
//! properties, `load`/`apply` against `&dyn MacroCommand` via the
//! `edit_dialog_fields`/`apply_edit_dialog_fields` accessors (no
//! downcasting), `commit` write-back through the command mutex, and
//! `from_form`/`apply_to_form` Slint wrappers. `open_edit_*` is the
//! optional one-call lifecycle the shell can use instead of wiring the
//! callbacks itself.
//!
//! spec-faithful quirks preserved:
//! - `SaveCommand` trim/store split per form: COMMENT/LABEL/MESSAGE BOX/
//!   IF MESSAGE store `Text.Trim()`; GOTO/RAS store the control text
//!   VERBATIM (only the emptiness check trims). An untouched stored
//!   value keeps its padding — and a whitespace-only stored value
//!   survives OK — instead of being trimmed away or rejected as
//!   blank; newly entered blank text still rejects. PLAY MACRO/OPEN URL
//!   strip a quoted/padded paste spelling before storing; RUN
//!   CSHARP stores `Text.Trim()`; IF CLIPBOARD stores the raw text.
//! - Single-line editors sanitize pasted CRLF on save
//!   (`single_line_text` in `dialogs_edit1`): Slint keeps the `\r`,
//!   and a stored raw `\r` would split the `.mcr` line on reload.
//!   A field left untouched keeps its stored value verbatim,
//!   though: the field cannot hold a stored CR/LF (or a
//!   padded/quoted path spelling), and OK must not overwrite it
//!   with the mangled/healed spelling when only another field
//!   changed (`preserved_*_field` in `dialogs_edit1`).
//! - OPEN URL rejects anything that is not an `http://`/`https://`
//!   address (case-sensitive, so `HTTP://…` still rejects) or that
//!   carries control characters; a quoted/padded paste spelling
//!   strips before storing (see `path_field_text`).
//! - PLAY MACRO rejects blank paths and length > 256 with two
//!   different MessageBox texts; a quoted/padded paste spelling
//!   strips before storing (see `path_field_text`).
//! - REPEAT writes all six serialized fields; the mode setters zero
//!   `RepeatCount` when a dynamic mode is enabled (engine accessor
//!   reproduces the specified property order). Load maps the three flags onto
//!   the four radios with the specified radio-group priority
//!   random > clipboard > prompt > number.
//! - SHUTDOWN stores `SelectedIndex + 1` — combo text edits are ignored
//!   (the specified `DropDownList` is non-editable; our combo stays editable).
//! - IF CLIPBOARD's `Contains` flag is derived from the compare-mode
//!   radio exactly like `rbContains.Checked`; a stored `contains` flag
//!   that disagrees with `compare_type` is not shown (the specified
//!   `*_Load` only reads `CompareType`).
//! - `btnTest` (`BaseEditIfForm`) runs `SaveCommand()` then
//!   `EvaluateCondition()`; a failed save leaves the command unchanged
//!   and the OLD values are still evaluated — mirrored by the `test_*`
//!   helpers which commit best-effort then evaluate the effective
//!   fields. OPEN URL's "Test launch" likewise runs `SaveCommand()`
//!   then `ProcessCommand()` regardless of validation.
//! - RUN CSHARP edits/serializes `csharp_code` 1:1; playback stays
//!   unsupported — `RunCSharpCommand::process` still reports
//!   `RUN_CSHARP_UNSUPPORTED_MESSAGE`.
//!
//! internal notes:
//! - `MessageBox.Show` texts are returned via [`DialogReject::Message`]
//!   / reported through [`EditDialogHooks::notify`]; the shell owns the
//!   actual popup (same split as `dialogs_edit1`/`dialogs_edit2`).
//! - `ComboBox.Sorted = true` is approximated by the case-insensitive
//!   sort used across the dialog modules.
//! - `EditRasForm_Load` reads `rasphone.pbk` INI sections via
//!   `RASHelper.GetRASConnectionsFromFile` — implemented in [`ras_pbk`]
//!   (Windows `%ProgramData%`/`%APPDATA%` paths exact; macOS/Linux use
//!   documented config-root approximations; missing file -> empty).
//! - `EditPlayMacroForm.btnBrowse` opens an `OpenFileDialog` with the
//!   `Macro files (*.mcr)|*.mcr|All files (*.*)|*.*` filter; `rfd` is
//!   not a `ui` dependency, so [`open_edit_play_macro`] takes a
//!   `browse` callback returning the picked path (or `None`).
//! - IF ITERATION's `btnTest` evaluates with an empty repeater stack
//!   (`RepeatersStack` is empty while editing) — always `False`, or the
//!   `% 0` throw -> "Error. Could not test the IF command." when the
//!   stored `IterationNumber` is 0 with MOD set.
//! - `DialogSession`/`finish_dialog` are private to `dialogs_edit1`;
//!   small local copies live here (same as `dialogs_edit2`'s local
//!   `lock_command`/`notify_reject`/`string_model`, which are reused).
//! - The `btnTest` result MessageBox has a separate title in C#; the
//!   single-string notify shows `"Testing the IF-command: True|False"`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use openrecorder_engine::command::{
    parse_numeric, window_caption_is_blank, CommentDialogFields, EditDialogFields,
    GotoDialogFields, IfClipDialogFields, IfCurIterDialogFields, IfMessageDialogFields,
    LabelDialogFields, MacroCommand, MessageBoxDialogFields, PlayMacroDialogFields,
    RasDialogFields, RepeatDialogFields, RunCSharpDialogFields, SharedCommand,
    ShutdownDialogFields, UrlDialogFields,
};
use openrecorder_engine::commands_if::{IfClipboardCommand, IfCurIterCommand, IfMessageCommand};
use openrecorder_engine::primitives::ClipboardCompareType;
use openrecorder_engine::{MacroCommandsCollection, PlatformHost, PlaybackHost};
use slint::ComponentHandle;

use crate::dialogs_edit1::impl_focus_field;
use crate::dialogs_edit1::{
    arm_prevent_form_close, multiline_text, notify_reject_focus, path_field_text,
    preserved_path_field, preserved_single_line_field, preserved_text_field,
    preserved_trimmed_field, reject_escaped_last_field_unrepresentable, reject_field_line_break,
    reject_if_clipboard_text_unrepresentable, reject_path_line_break,
    reject_repeat_prompt_unrepresentable, reject_trailing_nul, text_has_line_break, DialogOutcome,
    DialogReject, EditDialogHooks, FocusField, NotifyRequest,
};
use crate::dialogs_edit2::{
    lock_command, notify_reject, string_model, INVALID_PATH_MESSAGE, INVALID_TEXT_MESSAGE,
};
use crate::dialogs_edit3::{
    if_test_result_text, IF_HELP_MESSAGE, IF_TEST_ERROR_MESSAGE, IF_TEST_TITLE,
};
use crate::{
    EditCSharpForm, EditCommentForm, EditGotoForm, EditIfClipForm, EditIfCurIterForm,
    EditIfMessageForm, EditLabelForm, EditMessageBoxForm, EditPlayMacroForm, EditRasForm,
    EditRepeatForm, EditShutdownForm, EditURLForm,
};

// `focus-field` forwarders — the batch-4 dialogs whose `SaveCommand`
// calls `Control.Focus()` (IF CUR ITERATION and SHUTDOWN have no
// `.Focus()` site and get none; RAS gets one for the line-break
// rejection below).
impl_focus_field!(
    EditCommentForm,
    EditCSharpForm,
    EditGotoForm,
    EditIfClipForm,
    EditIfMessageForm,
    EditLabelForm,
    EditMessageBoxForm,
    EditPlayMacroForm,
    EditRasForm,
    EditRepeatForm,
    EditURLForm,
);

// ===========================================================================
// Shared constants (verbatim C# MessageBox texts) + dialog session
// ===========================================================================

/// `EditCommentForm.SaveCommand` rejection.
pub const INVALID_COMMENT_MESSAGE: &str = "Enter a comment please";
/// `EditLabelForm`/`EditGotoForm.SaveCommand` rejection.
pub const INVALID_LABEL_MESSAGE: &str = "Enter a label name please";
/// `EditURLForm.SaveCommand` rejection (not an http(s) web address).
pub const INVALID_URL_MESSAGE: &str = "Enter a valid URL please";
/// `EditCSharpForm.SaveCommand` rejection (blank / no `Program` / no `Main()`).
pub const INVALID_CSHARP_MESSAGE: &str = "Enter valid code please";
/// `EditRepeatForm.SaveCommand` rejection (zero count in the active mode).
pub const INVALID_REPEAT_NUMBER_MESSAGE: &str = "Enter a valid number please";
/// `EditIfClipForm.SaveCommand` rejection — distinct from the batch-2
/// `INVALID_CLIP_TEXT_MESSAGE` ("Enter valid text please", which is
/// `EditSetClipForm`'s wording; the IF form says "Enter a valid text").
pub const INVALID_IF_CLIP_TEXT_MESSAGE: &str = "Enter a valid text please";
/// `EditIfClipForm` GreaterThan rejection — the compared text is not
/// a number the clipboard can be greater than, so the condition
/// could never match (or, under NOT, would always match).
pub const INVALID_IF_CLIP_NUMBER_MESSAGE: &str =
    "Enter a valid number please — Greater Than compares the clipboard as a number, so this text could never match";
/// `EditPlayMacroForm.SaveCommand` second rejection (`Trim().Length > 256`).
pub const PLAY_MACRO_PATH_TOO_LONG_MESSAGE: &str =
    "The file path appears to be too long, make sure the path does not exceed 256 characters.";

/// `EditPlayMacroForm` path length gate (`Trim().Length > 256`).
const PLAY_MACRO_PATH_MAX: usize = 256;
/// `EditRepeatForm` `txtRepeatCount` designer range 0..=100000.
const REPEAT_COUNT_MAX: i64 = 100_000;
/// `EditRepeatForm` `txtRandomRepeatNumberUpperLimit` range 0..=100
/// (designer leaves `Maximum` at the NumericUpDown default).
const REPEAT_UPPER_MAX: i64 = 100;
/// `EditIfCurIterForm` `numericUpDown1` designer range 1..=100000.
const IF_ITER_MIN: i64 = 1;
const IF_ITER_MAX: i64 = 100_000;
/// `EditShutdownForm` combo has 4 items; `SelectedIndex` is 0..=3
/// (or -1 for an empty selection, which stores `ShutType` 0 like the specified).
const SHUTDOWN_INDEX_MAX: i32 = 3;

/// `ComboBox.Sorted = true` approximation shared with the other dialog
/// modules — case-insensitive primary, ordinal tie-break.
pub fn sorted_combo_values(mut items: Vec<String>) -> Vec<String> {
    items.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    items
}

/// `EditGotoForm_Load`/`FindAllLabels`: iterates `listCommands.Items`
/// and adds EVERY `LabelCommand.LabelName` — labels added via
/// import/paste/undo-insert appear too (the document has no label map),
/// and duplicate names produce duplicate combo rows like the specified.
pub fn label_values_for_dialog(collection: &MacroCommandsCollection) -> Vec<String> {
    sorted_combo_values(
        collection
            .commands()
            .iter()
            .filter_map(|c| {
                c.lock()
                    .ok()
                    .and_then(|k| k.label_name().map(str::to_string))
            })
            .collect(),
    )
}

struct DialogSession {
    finished: bool,
    on_closed: Option<Box<dyn FnOnce(DialogOutcome)>>,
    /// `BaseEditForm.PreventFormClose` — armed by a FAILED
    /// `SaveCommand` on the `btnTest` path (through
    /// [`EditDialogHooks::prevent_form_close`]); [`finish_dialog`]
    /// consumes it once: the NEXT close of any kind is cancelled.
    prevent_form_close: Rc<Cell<bool>>,
}

/// Whether this dialog already closed (OK/Cancel/native X). Every
/// callback that mutates the command or other app state must check
/// this first: the forms are modeless, so a queued second event can
/// arrive after the first close hid the window — `finish_dialog`
/// alone only single-shots the `on_closed` bookkeeping, which runs
/// AFTER an OK handler has already marked dirty and re-applied its
/// draft (a queued OK after Cancel would commit an edit the user
/// just cancelled; a queued IF Test would do the same, since Test
/// saves the draft before evaluating; a queued URL Test would launch
/// the browser from a closed dialog). A validation-rejected OK and
/// a close cancelled by the `PreventFormClose` latch never finish
/// the session, so retries stay live.
fn session_finished(session: &Rc<RefCell<DialogSession>>) -> bool {
    session.borrow().finished
}

/// Hide the window and report the outcome exactly once (OK after a
/// successful `SaveCommand`, or Cancel). Local copy of the
/// `dialogs_edit1` helper, which is private to that module.
/// Returns `false` when the specified `PreventFormClose` latch cancelled this
/// close attempt — the window stays open and nothing is reported.
fn finish_dialog<C: ComponentHandle>(
    weak: &slint::Weak<C>,
    session: &Rc<RefCell<DialogSession>>,
    outcome: DialogOutcome,
) -> bool {
    // `OnClosing`: `e.Cancel = PreventFormClose; PreventFormClose =
    // false` — runs for EVERY close attempt (OK, Cancel, X alike).
    if session.borrow().prevent_form_close.replace(false) {
        return false;
    }
    let cb = {
        let mut s = session.borrow_mut();
        if s.finished {
            return true;
        }
        s.finished = true;
        s.on_closed.take()
    };
    // Same ordering rule as `dialogs_edit1::finish_dialog`: the close
    // callback (hotkey resume + pending-dialog heal) runs BEFORE
    // `hide()` so a `hide` panic can't latch `hotkeys_suspended`.
    if let Some(cb) = cb {
        cb(outcome);
    }
    if let Some(f) = weak.upgrade() {
        let _ = f.hide();
    }
    true
}

fn new_session(on_closed: impl FnOnce(DialogOutcome) + 'static) -> Rc<RefCell<DialogSession>> {
    Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
        prevent_form_close: Rc::new(Cell::new(false)),
    }))
}

/// `BaseEditForm.OnClosing`'s latch consumption for paths that don't
/// reach [`finish_dialog`] (a rejected OK still ran `OnClosing` in C#
/// and reset the flag).
fn take_prevent_close(session: &Rc<RefCell<DialogSession>>) {
    session.borrow().prevent_form_close.replace(false);
}

/// Wire the session's `PreventFormClose` cell into `hooks` so the
/// `btnTest` `SaveCommand` helpers can arm it — call once per opener
/// before the hooks are cloned into the callbacks.
fn hooks_with_prevent_close(
    mut hooks: EditDialogHooks,
    session: &Rc<RefCell<DialogSession>>,
) -> EditDialogHooks {
    hooks.prevent_form_close = Some(Rc::clone(&session.borrow().prevent_form_close));
    hooks
}

/// `btnTest_Click` result box — the specified `MessageBox.Show(ok.ToString(),
/// "Testing the IF-command")` collapsed into the single-string notify.
fn notify_if_result(hooks: &EditDialogHooks, result: Option<bool>) {
    let Some(ok) = result else {
        return;
    };
    if let Some(notify) = &hooks.notify {
        notify(NotifyRequest::titled(
            if_test_result_text(ok),
            IF_TEST_TITLE,
        ));
    }
}

/// `btnTest_Click`'s catch arm — a panicking `EvaluateCondition` shows
/// "Error. Could not test the IF command." instead of unwinding through
/// the Slint callback.
fn notify_request_plain_error(hooks: &EditDialogHooks) {
    if let Some(notify) = &hooks.notify {
        notify(NotifyRequest::plain(IF_TEST_ERROR_MESSAGE));
    }
}

/// Whether a single-line field still shows a stored whitespace-only
/// value untouched. Such a value is real stored data — a COMMENT's
/// text, or a LABEL/GOTO pair whose name is spaces, round-trips
/// through the macro file and the pair still matches at playback —
/// so an untouched OK must keep it instead of rejecting it as blank
/// and trapping the dialog until the value is changed. The form
/// hands a stored LF back as a space (the CR is kept), so that
/// spelling counts as untouched too; editing the value into
/// different whitespace, typing whitespace over a non-blank stored
/// value, and the empty insert default all still reject.
fn untouched_whitespace_single_line(prev: &str, field: &str) -> bool {
    !prev.is_empty()
        && prev.trim().is_empty()
        && (field == prev || field == prev.replace('\n', " "))
}

/// Resolve a MESSAGE BOX / IF MESSAGE field against the stored
/// text it was loaded from. `None` is the blank rejection.
///
/// The stored text may carry leading/trailing padding or blank
/// lines (a hand-edited or shared macro file; playback shows the
/// text exactly as stored, and it round-trips through the file),
/// but `SaveCommand` trims, so a plain OK used to silently rewrite
/// it trimmed — and a whitespace-only stored text was rejected as
/// blank outright, trapping the dialog. Judging "untouched" by the
/// trimmed, CRLF-normalised spelling (the form returns LF for a
/// stored CRLF) keeps the stored text verbatim on such an OK, like
/// the preserved single-line fields; a whitespace-only text counts
/// as untouched only while the field still holds that exact
/// whitespace, so newly entered blank text still rejects.
fn message_text_to_store(prev: &str, field: &str) -> Option<String> {
    let normalized = multiline_text(field.trim());
    if normalized.is_empty() {
        let untouched_whitespace = !prev.is_empty()
            && prev.trim().is_empty()
            && multiline_text(field) == multiline_text(prev);
        return untouched_whitespace.then(|| prev.to_string());
    }
    if normalized == multiline_text(prev.trim()) {
        Some(prev.to_string())
    } else {
        Some(normalized)
    }
}

// ===========================================================================
// COMMENT — EditCommentForm / CommentCommand
// ===========================================================================

/// `EditCommentForm` field state — mirrors the `.slint` in-out props.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommentDraft {
    pub text: String,
}

/// Comment text made safe to store on one `.mcr` line.
///
/// Like [`single_line_text`], a pasted line break becomes the one
/// space the single-line editor shows — but a LONE `\r` (CR-only
/// line breaks, which the editor keeps verbatim just like the `\r`
/// of a CRLF paste) must become that space too: dropping it joined
/// the words around it (`first\rsecond` was stored as
/// `firstsecond`). A `\r` already followed by the space the editor
/// substituted for `\n`, or by a raw `\n`, adds nothing. NULs are
/// dropped as well: a trailing NUL is line-boundary padding to the
/// `.mcr` loader, so `note\0` silently reloaded as `note` and a
/// comment of only NULs — accepted here, since `Trim` does not
/// remove them — reloaded as the empty comment this dialog
/// rejects; an interior NUL also truncates the row's accessible
/// description and clipboard copies of the command.
fn comment_text(text: &str) -> String {
    if !text.contains(['\r', '\n', '\0']) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\0' => {}
            '\n' => out.push(' '),
            '\r' => match chars.peek() {
                // CRLF (raw, or as the editor's `\r` + substituted
                // space): the following char is the one separator.
                Some('\n' | ' ') => {}
                _ => out.push(' '),
            },
            _ => out.push(c),
        }
    }
    out
}

impl CommentDraft {
    /// `EditCommentForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Comment(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self { text: f.text })
    }

    /// `SaveCommand` — `Trim()==""` rejected; the TRIMMED text stored.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Comment(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let comment = preserved_single_line_field(&prev.text, &self.text, |text| {
            comment_text(text).trim().to_string()
        });
        if comment.normalized.is_empty()
            && !untouched_whitespace_single_line(&prev.text, &self.text)
        {
            return Err(DialogReject::MessageFocused {
                text: INVALID_COMMENT_MESSAGE,
                focus: "comment",
            });
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::Comment(CommentDialogFields {
            text: comment.stored,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditCommentForm) -> Self {
        Self {
            text: form.get_comment_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditCommentForm) {
        form.set_comment_text(self.text.as_str().into());
    }
}

// ===========================================================================
// RUN CSHARP — EditCSharpForm / RunCSharpCommand
// ===========================================================================

/// `EditCSharpForm` field state. `code` keeps the source verbatim
/// (CRLF included) so `to_line`'s `{#crlf#}` escaping round-trips 1:1.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CSharpDraft {
    pub code: String,
}

/// Blank out C# comments and string/char literals (same byte
/// length, newlines kept), leaving only code. Interpolated-string
/// holes stay code — a nested literal inside a hole is blanked by
/// the same scan — so a `Main(` that exists only inside a comment
/// or a literal cannot masquerade as an entry point, and a quote
/// or brace inside a literal cannot hide a real one after it.
/// Unterminated constructs blank to end of input/line, matching
/// how the compiler would swallow them (the code is invalid then
/// anyway; the dialog only needs to not invent an entry point).
fn mask_csharp_literals(code: &str) -> String {
    #[derive(Clone, Copy)]
    enum Frame {
        /// Ordinary code. `hole` > 0 inside an interpolation hole
        /// opened by that many braces; `depth` counts `{` opened
        /// inside the hole.
        Code { depth: usize, hole: usize },
        Str { verbatim: bool, dollars: usize, raw_quotes: usize },
    }
    let src = code.as_bytes();
    let mut out = src.to_vec();
    let mut blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut out[from..to] {
            if *b != b'\n' && *b != b'\r' {
                *b = b' ';
            }
        }
    };
    let run = |mut i: usize, byte: u8| {
        let start = i;
        while i < src.len() && src[i] == byte {
            i += 1;
        }
        i - start
    };
    let mut stack = vec![Frame::Code { depth: 0, hole: 0 }];
    let mut i = 0;
    while i < src.len() {
        match *stack.last().unwrap() {
            Frame::Code { depth, hole } => {
                if src[i..].starts_with(b"//") {
                    let end = src[i..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(src.len(), |p| i + p);
                    blank(&mut out, i, end);
                    i = end;
                } else if src[i..].starts_with(b"/*") {
                    let end = src[i + 2..]
                        .windows(2)
                        .position(|w| w == b"*/")
                        .map_or(src.len(), |p| i + 2 + p + 2);
                    blank(&mut out, i, end);
                    i = end;
                } else if src[i] == b'\'' {
                    // Char literal, if it closes on this line.
                    let mut j = i + 1;
                    let mut closed = false;
                    while j < src.len() && src[j] != b'\n' {
                        match src[j] {
                            b'\\' => j += 1,
                            b'\'' => {
                                closed = true;
                                break;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    if closed {
                        blank(&mut out, i, j + 1);
                        i = j + 1;
                    } else {
                        i += 1;
                    }
                } else if let Some((dollars, verbatim, quotes, prefix_len)) =
                    string_prefix(&src[i..])
                {
                    let raw_quotes = if quotes >= 3 { quotes } else { 0 };
                    blank(&mut out, i, i + prefix_len + quotes);
                    i += prefix_len + quotes;
                    // A 2-quote run is a complete empty string;
                    // only 1-quote and raw openers enter a frame.
                    if quotes != 2 {
                        stack.push(Frame::Str {
                            verbatim,
                            dollars,
                            raw_quotes,
                        });
                    }
                } else if src[i] == b'{' {
                    if hole > 0 {
                        *stack.last_mut().unwrap() =
                            Frame::Code { depth: depth + 1, hole };
                    }
                    i += 1;
                } else if src[i] == b'}' {
                    let braces = run(i, b'}');
                    if hole > 0 && depth == 0 && braces >= hole {
                        blank(&mut out, i, i + hole);
                        i += hole;
                        stack.pop();
                    } else {
                        if hole > 0 && depth > 0 {
                            *stack.last_mut().unwrap() =
                                Frame::Code { depth: depth - 1, hole };
                        }
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            Frame::Str { verbatim, dollars, raw_quotes } => {
                if raw_quotes > 0 && src[i] == b'"' && run(i, b'"') >= raw_quotes {
                    let quotes = run(i, b'"');
                    blank(&mut out, i, i + quotes);
                    i += quotes;
                    stack.pop();
                } else if raw_quotes == 0 && !verbatim && src[i] == b'\\' {
                    blank(&mut out, i, (i + 2).min(src.len()));
                    i = (i + 2).min(src.len());
                } else if raw_quotes == 0 && src[i] == b'"' {
                    if verbatim && src.get(i + 1) == Some(&b'"') {
                        blank(&mut out, i, i + 2);
                        i += 2;
                    } else {
                        blank(&mut out, i, i + 1);
                        i += 1;
                        stack.pop();
                    }
                } else if raw_quotes == 0 && !verbatim && src[i] == b'\n' {
                    // Unterminated regular string ends at the line.
                    stack.pop();
                } else if dollars > 0 && src[i] == b'{' {
                    let braces = run(i, b'{');
                    blank(&mut out, i, i + braces);
                    i += braces;
                    // `2*dollars` braces are an escaped literal
                    // brace; a remainder of at least `dollars`
                    // opens a hole.
                    if braces % (2 * dollars) >= dollars {
                        stack.push(Frame::Code { depth: 0, hole: dollars });
                    }
                } else {
                    blank(&mut out, i, i + 1);
                    i += 1;
                }
            }
        }
    }
    // Blanking only ever writes ASCII spaces over whole bytes, so
    // the result is still valid UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| code.to_string())
}

/// If `src` starts a C# string literal (`"`, `$"`, `@"`, `$@"`,
/// `@$"`, raw `"""` with optional `$`s), return
/// `(dollars, verbatim, quote_run, prefix_len)`.
fn string_prefix(src: &[u8]) -> Option<(usize, bool, usize, usize)> {
    let mut i = 0;
    let mut dollars = 0;
    let mut verbatim = false;
    // `$`s and at most one `@`, in either order (`$@"` / `@$"`).
    loop {
        match src.get(i) {
            Some(b'$') => dollars += 1,
            Some(b'@') if !verbatim => verbatim = true,
            _ => break,
        }
        i += 1;
    }
    if src.get(i) != Some(&b'"') {
        return None;
    }
    let mut quotes = 0;
    while src.get(i + quotes) == Some(&b'"') {
        quotes += 1;
    }
    Some((dollars, verbatim, quotes, i))
}

/// Whether `masked` (comments/literals blanked by
/// [`mask_csharp_literals`]) mentions `Program` as an identifier
/// in actual code. The raw substring check this replaces passed
/// when `Program` existed only in a comment or literal — or as
/// part of a longer name (`Program2`, `MyProgram`) — so code with
/// no Program class at all saved fine.
fn has_program_identifier(masked: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = masked[from..].find("Program") {
        let at = from + rel;
        let boundary_before = masked[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        let boundary_after = masked[at + "Program".len()..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if boundary_before && boundary_after {
            return true;
        }
        from = at + "Program".len();
    }
    false
}

/// Entry-point check for `SaveCommand`: a `Main` definition in
/// actual code (`masked` has comments/literals blanked, so
/// `Main(` inside one does not count) that the runner can
/// actually enter — `static`, returning `void`/`int`/`Task`/
/// `Task<int>` (or an unknown name that could alias one of
/// those), taking no parameters or one `string[]`. The
/// literal-substring check this replaces rejected the standard
/// `Main(string[] args)` (and `Main ()`) even though the runner
/// executes both fine; a comment between the name and the paren
/// (`Main /* entry */ ()`) is the same shape. Identifier
/// boundary matters: `DoMain(` / `éMain(` is not an entry point
/// (`@Main` is the same identifier and counts). A bare call
/// (`Main();`, `Program.Main();`, `return Main();`) is not a
/// definition either: a definition is preceded by its return
/// type, so the token before `Main` must be a type-ish
/// identifier (not an expression keyword) or `>` closing a
/// generic return type. An instance `Main`, a delegate named
/// `Main`, or a `Main` with a return type / parameter list the
/// compiler cannot use as an entry point (`static string
/// Main()`, `Main(int x)`) used to pass here and only fail when
/// the runner compiled the code at playback.
fn has_main_entry(masked: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = masked[from..].find("Main") {
        let at = from + rel;
        // Boundary on the untrimmed char: `void Main` is bounded
        // by the space, `éMain` is one identifier, `@Main` is a
        // verbatim spelling of the same name.
        let boundary_before = masked[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        let after = masked[at + 4..].trim_start();
        if boundary_before && after.starts_with('(') {
            let open = masked.len() - after.len();
            if let Some(close) = matching_close(masked.as_bytes(), open, b'(', b')') {
                let params = &masked[open + 1..close];
                // The declaration header since the previous
                // member boundary carries the modifiers.
                let header_start = masked[..at]
                    .rfind([';', '{', '}'])
                    .map_or(0, |p| p + 1);
                let header = &masked[header_start..at];
                let before = masked[..at]
                    .strip_suffix('@')
                    .unwrap_or(&masked[..at])
                    .trim_end();
                if preceded_by_return_type(before)
                    && contains_word(header, "static")
                    && !contains_word(header, "delegate")
                    && return_type_can_be_entry(before, header)
                    && params_can_be_entry(params)
                {
                    return true;
                }
            }
        }
        from = at + 4;
    }
    false
}

/// Whether the masked code before a `Main(` looks like a return
/// type rather than an expression the call sits in.
fn preceded_by_return_type(before: &str) -> bool {
    let Some(last) = before.chars().next_back() else {
        return false;
    };
    match last {
        // `Task<int> Main`, but not `x => Main()`, `x >= Main()`,
        // `x >> Main()` or `p->Main()`.
        '>' => !matches!(
            before[..before.len() - 1].trim_end().chars().next_back(),
            Some('=' | '-' | '>')
        ),
        // `string[] Main` is a definition shape; whether an
        // array return can be an entry point is judged by
        // [`return_type_can_be_entry`].
        ']' => true,
        c if c.is_alphanumeric() || c == '_' => {
            // Keywords that precede a call expression, not a
            // return type (`void`/`int`/`Task`/`async` … pass).
            !matches!(
                last_identifier(before),
                Some(
                    "return" | "await" | "case" | "throw" | "new" | "else" | "do" | "yield"
                        | "goto" | "in" | "is" | "as" | "typeof" | "nameof" | "sizeof"
                        | "checked" | "unchecked" | "lock" | "using" | "while" | "if"
                        | "switch" | "catch" | "for" | "foreach"
                )
            )
        }
        _ => false,
    }
}

/// Type names that are definitely not an entry-point return,
/// generic argument, or parameter element. Unknown names pass:
/// they could be an alias (`using T = System.Threading.Tasks.Task;`)
/// the lexical scan cannot resolve, and rejecting them would
/// trap code the runner executes fine.
const NON_ENTRY_TYPES: &[&str] = &[
    "string", "bool", "char", "byte", "sbyte", "short", "ushort", "uint", "long", "ulong",
    "float", "double", "decimal", "object", "dynamic", "var", "nint", "nuint", "ValueTask",
    "Void",
];

/// Whether the return type ending at `before` (the masked code
/// right before `Main`, trimmed) can be an entry point's:
/// `void`, `int`, `Task`, `Task<int>`, or an unknown name.
fn return_type_can_be_entry(before: &str, header: &str) -> bool {
    match before.chars().next_back() {
        // An array return (`string[] Main`) never is.
        Some(']') => false,
        Some('>') => {
            // Only `Task<...>` with an int-like argument is;
            // `List<int>` / `Task<string>` are not, and an alias
            // cannot name an open generic, so the base name is
            // decisive here.
            let bytes = before.as_bytes();
            let mut depth = 0usize;
            let mut open = None;
            for i in (0..bytes.len()).rev() {
                match bytes[i] {
                    b'>' => depth += 1,
                    b'<' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(open) = open else {
                return false;
            };
            if last_identifier(before[..open].trim_end()) != Some("Task") {
                return false;
            }
            let inner = before[open + 1..before.len() - 1].trim();
            !inner.is_empty()
                && inner
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ':' | '@' | ' '))
                && !matches!(last_identifier(inner), Some(w) if w == "void" || NON_ENTRY_TYPES.contains(&w))
        }
        _ => match last_identifier(before) {
            Some(word) => {
                !NON_ENTRY_TYPES.contains(&word)
                    // `async void` / `async int` Main is not an
                    // entry point; `async Task` (or an alias) is.
                    && !(contains_word(header, "async") && matches!(word, "void" | "int"))
            }
            None => false,
        },
    }
}

/// Whether a `Main` parameter list can be an entry point's:
/// empty, or one `string[]` parameter (qualified / `params` /
/// attributed spellings included, unknown element names treated
/// as possible aliases).
fn params_can_be_entry(params: &str) -> bool {
    let params = params.trim();
    if params.is_empty() {
        return true;
    }
    if top_level_byte(params, b',').is_some() {
        return false;
    }
    // A default value does not change the parameter type; judge
    // the declaration before it.
    let decl = match top_level_byte(params, b'=') {
        Some(eq) => params[..eq].trim_end(),
        None => params,
    };
    // Strip parameter attributes and the `params` modifier.
    let mut rest = decl;
    loop {
        rest = rest.trim_start();
        if rest.starts_with('[') {
            let Some(close) = matching_close(rest.as_bytes(), 0, b'[', b']') else {
                return false;
            };
            rest = &rest[close + 1..];
        } else if let Some(stripped) = strip_word(rest, "params") {
            rest = stripped;
        } else {
            break;
        }
    }
    // `ref` / `out` / `in` / `scoped` parameters cannot be the
    // entry point's argument array.
    if ["ref", "out", "in", "scoped"]
        .iter()
        .any(|w| strip_word(rest, w).is_some())
    {
        return false;
    }
    // Split off the parameter name; what remains is the type.
    let Some(name) = last_identifier(rest) else {
        return false;
    };
    let type_part = rest[..rest.len() - name.len()]
        .trim_end()
        .strip_suffix('@')
        .unwrap_or(rest[..rest.len() - name.len()].trim_end())
        .trim_end();
    // `string[]? args` / `string?[] args`: one rank-1 array.
    let type_part = type_part.strip_suffix('?').unwrap_or(type_part).trim_end();
    let Some(array) = type_part.strip_suffix(']') else {
        return false;
    };
    let Some(open) = array.rfind('[') else {
        return false;
    };
    if !array[open + 1..].trim().is_empty() {
        return false;
    }
    let element = array[..open].trim_end();
    let element = element.strip_suffix('?').unwrap_or(element).trim_end();
    // Jagged / generic / pointer elements are not `string`.
    if element.is_empty()
        || element.ends_with([']', '>', ')'])
        || element.contains('*')
    {
        return false;
    }
    match last_identifier(element) {
        // The one element type that is the entry point's.
        Some("string" | "String") => true,
        Some(w) => w != "void" && !NON_ENTRY_TYPES.contains(&w),
        None => false,
    }
}

/// Index of the bracket matching the one at `open`, if balanced.
fn matching_close(bytes: &[u8], open: usize, open_b: u8, close_b: u8) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        if b == open_b {
            depth += 1;
        } else if b == close_b {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Index of `target` at the top level of a parameter list —
/// outside `()`/`[]`/`{}` and outside a generic argument list
/// (`Dictionary<int, string>` holds no parameter separator).
/// For `=` only a plain assignment counts, not `==`/`=>`/`>=`.
fn top_level_byte(params: &str, target: u8) -> Option<usize> {
    let bytes = params.as_bytes();
    let (mut paren, mut bracket, mut brace, mut angle) = (0usize, 0usize, 0usize, 0usize);
    let prev_non_space = |i: usize| {
        bytes[..i]
            .iter()
            .rev()
            .find(|b| !b.is_ascii_whitespace())
            .copied()
    };
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'<' if prev_non_space(i).is_some_and(|p| p.is_ascii_alphanumeric() || p == b'>') => {
                angle += 1;
            }
            b'>' if angle > 0 && !matches!(prev_non_space(i), Some(b'=' | b'-')) => {
                angle -= 1;
            }
            _ if b == target && paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                if target == b'='
                    && (matches!(prev_non_space(i), Some(b'=' | b'<' | b'>' | b'!'))
                        || matches!(bytes.get(i + 1), Some(b'=' | b'>')))
                {
                    continue;
                }
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

/// Whether `text` contains `word` as a whole identifier.
fn contains_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|w| w == word)
}

/// `text` without a leading whole-word `word`, if it starts so.
fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    rest.chars()
        .next()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        .then_some(rest)
}

/// The trailing identifier of `text`, if it ends with one.
fn last_identifier(text: &str) -> Option<&str> {
    let text = text.trim_end();
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
        .last()
        .map(|(i, _)| i)?;
    Some(&text[start..])
}

impl CSharpDraft {
    /// `EditCSharpForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::RunCSharp(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            code: f.csharp_code,
        })
    }

    /// `SaveCommand` — blank, no `Program` identifier in actual
    /// code, or no suitable `Main` entry point rejected; the
    /// TRIMMED code stored.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        if !matches!(
            cmd.edit_dialog_fields(),
            Some(EditDialogFields::RunCSharp(_))
        ) {
            return Err(DialogReject::WrongCommand);
        }
        let masked = mask_csharp_literals(&self.code);
        if self.code.trim().is_empty()
            || !has_program_identifier(&masked)
            || !has_main_entry(&masked)
        {
            return Err(DialogReject::MessageFocused {
                text: INVALID_CSHARP_MESSAGE,
                focus: "code",
            });
        }
        let csharp_code = multiline_text(self.code.trim());
        // The code is the only field and the loader re-joins the
        // tail, so a spaced ternary colon round-trips; the writer
        // carries a trailing " :" / lone ":" too — no separator
        // check.
        // The code field escapes only line breaks, so a literal
        // "{#crlf#}" in the source (e.g. in a string) would read
        // back as a line break on save/reload.
        if csharp_code.contains("{#crlf#}") {
            return Err(DialogReject::Message(
                "This code cannot contain \"{#crlf#}\" — the macro file format uses that spelling to store a line break, so it would change when the macro is saved and reloaded. Please change it.",
            ));
        }
        // A trailing NUL (the trim above can expose one from
        // "}\0 ") round-trips like an interior one: the writer
        // shields it behind the sacrificial suffix instead of
        // leaving it as line-boundary padding.
        cmd.apply_edit_dialog_fields(&EditDialogFields::RunCSharp(RunCSharpDialogFields {
            csharp_code,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditCSharpForm) -> Self {
        Self {
            code: form.get_code().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditCSharpForm) {
        form.set_code(self.code.as_str().into());
    }
}

// ===========================================================================
// GOTO — EditGotoForm / GotoCommand
// ===========================================================================

/// `EditGotoForm` field state. `label_index` mirrors the combo selection;
/// `SaveCommand` stores the combo TEXT, not the index.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GotoDraft {
    pub label_name: String,
    pub label_index: i32,
}

impl GotoDraft {
    /// `EditGotoForm_Load` — the combo items are filled separately via
    /// [`label_values_for_dialog`].
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Goto(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            label_name: f.label_name,
            label_index: -1,
        })
    }

    /// `SaveCommand` — blank (after `Trim`) rejected; the combo text is
    /// stored VERBATIM.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Goto(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // No separator check: GOTO is a raw last field whose
        // loader re-joins the tail, and the writer's sacrificial
        // suffix carries a trailing " :" / lone ":" and shields
        // a trailing NUL, so any label spelling round-trips.
        // A trailing NUL is still refused, though — not for the
        // file format but because no LABEL can carry one (the
        // LABEL prefix payload has no shield and its dialog
        // refuses it), so the jump could never match a label.
        let label = preserved_text_field(&prev.label_name, &self.label_name);
        if self.label_name.trim().is_empty()
            && !untouched_whitespace_single_line(&prev.label_name, &self.label_name)
        {
            return Err(DialogReject::MessageFocused {
                text: INVALID_LABEL_MESSAGE,
                focus: "label",
            });
        }
        if label.needs_representability_check() {
            reject_field_line_break(
                &self.label_name,
                "This label name contains a line break, which the macro file format cannot store — the name would change when the macro is saved and reloaded, and this jump would no longer match its LABEL. Please remove the line break.",
                "label",
            )?;
        }
        if label.needs_representability_check() && label.stored.ends_with('\0') {
            return Err(DialogReject::Message(
                "This label cannot end with a NUL character — no LABEL can end with one, so this jump would never match when the macro plays. Please remove it.",
            ));
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::Goto(GotoDialogFields {
            label_name: label.stored,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// ComboBox preselection on dialog load: index of the item matching
    /// the stored label name, or -1 when no LABEL carries it. The match
    /// must be EXACT: playback label lookup is case-sensitive ("Top"
    /// and "top" are distinct targets), and the combo syncs its text
    /// from the preselected index, so a case-insensitive preselect
    /// would silently rewrite the stored GOTO target on a no-op OK.
    pub fn preselect(&mut self, label_values: &[String]) {
        self.label_index = label_values
            .iter()
            .position(|v| v == &self.label_name)
            .map(|i| i as i32)
            .unwrap_or(-1);
    }

    pub fn from_form(form: &EditGotoForm) -> Self {
        Self {
            label_name: form.get_label_name().to_string(),
            label_index: form.get_label_index(),
        }
    }

    pub fn apply_to_form(&self, form: &EditGotoForm) {
        form.set_label_name(self.label_name.as_str().into());
        form.set_label_index(self.label_index);
    }
}

// ===========================================================================
// IF CLIPBOARD EQUALS — EditIfClipForm / IfClipboardCommand
// ===========================================================================

/// `EditIfClipForm` field state. `compare_mode` is the Slint radio
/// code: 0 Equals, 1 Contains, 2 GreaterThan, 3 Empty — the
/// `ClipboardCompareType` discriminants.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IfClipDraft {
    pub clipboard_text: String,
    pub not_equal: bool,
    pub compare_mode: i32,
}

/// `compare_mode` radio -> `ClipboardCompareType` (`rbEmpty`/`rbContains`/
/// `rbGreaterThan` checked in order, else Equals — the specified ternary).
fn clip_compare_type(mode: i32) -> ClipboardCompareType {
    match mode {
        1 => ClipboardCompareType::Contains,
        2 => ClipboardCompareType::GreaterThan,
        3 => ClipboardCompareType::Empty,
        _ => ClipboardCompareType::Equals,
    }
}

impl IfClipDraft {
    /// `EditIfClipForm_Load` — radios derive from `CompareType` only.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::IfClip(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            clipboard_text: f.compared_text,
            not_equal: f.not_equals,
            compare_mode: f.compare_type as i32,
        })
    }

    /// `SaveCommand` — `Text == ""` (NO trim in the specified) rejected unless
    /// the EMPTY radio is checked; all four values stored. A stored
    /// empty text in another mode is exempt while it stays in that
    /// mode: the loader accepts it and playback honours it (Contains
    /// "" is true exactly when the clipboard holds text, and NOT
    /// inverts either spelling), so rejecting it trapped an untouched
    /// OK — or one only toggling NOT — until the condition was
    /// changed into a different one. Fresh blank text, and switching
    /// a stored empty text to another non-EMPTY mode while blank,
    /// still reject. GreaterThan likewise refuses a newly entered
    /// compared text playback can never match: it parses both sides
    /// as numbers and the flag is false whenever either side fails
    /// to parse, and nothing is greater than NaN or +Infinity, so
    /// such a text makes the condition constant (always false, or
    /// always true under NOT) whatever the clipboard holds. An
    /// untouched stored GreaterThan text of that shape stays
    /// saveable, NOT toggle included, so a plain OK is not trapped;
    /// switching a stored non-numeric text into GreaterThan, or
    /// editing it to another non-numeric text, still rejects.
    /// `-Infinity` stays allowed: any numeric clipboard is greater
    /// than it.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IfClip(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let stored_empty_kept = prev.compared_text.is_empty()
            && clip_compare_type(self.compare_mode) == prev.compare_type;
        if self.clipboard_text.is_empty() && self.compare_mode != 3 && !stored_empty_kept {
            return Err(DialogReject::MessageFocused {
                text: INVALID_IF_CLIP_TEXT_MESSAGE,
                focus: "clip",
            });
        }
        let compared_text = multiline_text(&self.clipboard_text);
        // Judged against the NOT/compare tail actually stored:
        // a trailing " :" and an overlapping " : : " reload
        // exact at the load defaults and at a changed tail.
        reject_if_clipboard_text_unrepresentable(
            &compared_text,
            self.not_equal,
            clip_compare_type(self.compare_mode),
        )?;
        let stored_greater_than_kept = prev.compare_type == ClipboardCompareType::GreaterThan
            && compared_text == prev.compared_text;
        if self.compare_mode == 2
            && !stored_greater_than_kept
            && match parse_numeric(&compared_text) {
                None => true,
                Some(v) => v.is_nan() || v == f64::INFINITY,
            }
        {
            return Err(DialogReject::MessageFocused {
                text: INVALID_IF_CLIP_NUMBER_MESSAGE,
                focus: "clip",
            });
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::IfClip(IfClipDialogFields {
            compared_text,
            not_equals: self.not_equal,
            contains: self.compare_mode == 1,
            compare_type: clip_compare_type(self.compare_mode),
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// `btnTest_Click`: `SaveCommand()` (failures reported via
    /// `hooks.notify`, command keeps old values) then
    /// `EvaluateCondition()` on the effective fields.
    /// `None` when the command isn't an IF CLIPBOARD. `form` receives
    /// the specified `Control.Focus()` of a rejected save.
    pub fn test(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &EditDialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_form_close(hooks);
            notify_reject_focus(form, hooks, &reject);
        }
        let EditDialogFields::IfClip(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        Some(
            IfClipboardCommand {
                compared_text: f.compared_text,
                contains: f.contains,
                not_equals: f.not_equals,
                compare_type: f.compare_type,
            }
            .eval_condition(host),
        )
    }

    pub fn from_form(form: &EditIfClipForm) -> Self {
        Self {
            clipboard_text: form.get_clipboard_text().to_string(),
            not_equal: form.get_not_equal(),
            compare_mode: form.get_compare_mode(),
        }
    }

    pub fn apply_to_form(&self, form: &EditIfClipForm) {
        form.set_clipboard_text(self.clipboard_text.as_str().into());
        form.set_not_equal(self.not_equal);
        form.set_compare_mode(self.compare_mode);
    }
}

// ===========================================================================
// IF ITERATION EQUALS — EditIfCurIterForm / IfCurIterCommand
// ===========================================================================

/// `EditIfCurIterForm` field state. `iteration` is the NumericUpDown
/// value (designer range 1..=100000).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IfCurIterDraft {
    pub iteration: i64,
    /// Verbatim `WinSpinInt` text (E1): the widget only syncs `value`
    /// for plain-float text, so OK must parse this — cleared/garbage
    /// text rejects instead of silently keeping the old iteration.
    pub iteration_text: String,
    pub mod_check: bool,
}

impl IfCurIterDraft {
    /// `EditIfCurIterForm_Load` — `numericUpDown1.Value = IterationNumber`
    /// clamps to the control range like the specified assignment.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::IfCurIter(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        let iteration = f.iteration_number.clamp(IF_ITER_MIN, IF_ITER_MAX);
        Some(Self {
            iteration,
            iteration_text: iteration.to_string(),
            mod_check: f.mod_flag,
        })
    }

    /// `SaveCommand` — both fields stored. The C# NumericUpDown can't
    /// hold invalid text (it reverts on validation); the free-text port
    /// rejects unparseable text and keeps the dialog open, like the
    /// edit1/edit2 dialogs (E1).
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IfCurIter(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // A stored number outside the control range loads clamped
        // for display, and playback compares/modulos the stored
        // value itself (0 with MOD is its own error path, a number
        // past the max can still be reached by a long repeat). An
        // untouched field still holds exactly that clamped text, so
        // a no-op OK — or one only toggling MOD — must not silently
        // rewrite it to the bound, like the mouse dialog's
        // coordinate preservation. Edited text parses and clamps,
        // except below the minimum: the plain clamp turned a typed
        // 0, negative, or sub-1 fraction into 1, silently storing a
        // first-iteration match for a value that names no iteration
        // (and flipping a stored 0 the user retyped verbatim).
        // Reject it like garbage, as the zero-is-value fields do; a
        // fraction at or above 1 still truncates and over-max still
        // clamps.
        let iteration = if !(IF_ITER_MIN..=IF_ITER_MAX).contains(&prev.iteration_number)
            && self.iteration_text
                == prev
                    .iteration_number
                    .clamp(IF_ITER_MIN, IF_ITER_MAX)
                    .to_string()
        {
            prev.iteration_number
        } else {
            openrecorder_engine::parse_updown_decimal(&self.iteration_text)
                .filter(|v| *v >= IF_ITER_MIN as f64)
                .map(|v| v.trunc().clamp(IF_ITER_MIN as f64, IF_ITER_MAX as f64) as i64)
                .ok_or(DialogReject::InvalidNumber("Iteration number"))?
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::IfCurIter(IfCurIterDialogFields {
            iteration_number: iteration,
            mod_flag: self.mod_check,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// `btnTest_Click` — `RepeatersStack` is empty while editing, so the
    /// evaluation uses `current_iteration = None` (the specified `Peek()` catch
    /// yields `false`). A MOD check with `IterationNumber == 0` throws in
    /// C#; [`IfCurIterCommand::eval_condition`] returns `None` there and
    /// the verbatim error text is reported through `hooks.notify`.
    /// `None` when the command isn't an IF ITERATION.
    pub fn test(&self, cmd: &SharedCommand, hooks: &EditDialogHooks) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_form_close(hooks);
            notify_reject(hooks, &reject);
        }
        let EditDialogFields::IfCurIter(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        let effective = IfCurIterCommand {
            iteration_number: f.iteration_number,
            mod_flag: f.mod_flag,
        };
        match effective.eval_condition(None) {
            Some(ok) => Some(ok),
            None => {
                if let Some(notify) = &hooks.notify {
                    notify(NotifyRequest::plain(IF_TEST_ERROR_MESSAGE));
                }
                None
            }
        }
    }

    pub fn from_form(form: &EditIfCurIterForm) -> Self {
        Self {
            iteration: form.get_iteration() as i64,
            iteration_text: form.get_iteration_text().to_string(),
            mod_check: form.get_mod_check(),
        }
    }

    pub fn apply_to_form(&self, form: &EditIfCurIterForm) {
        let iteration = self.iteration.clamp(IF_ITER_MIN, IF_ITER_MAX);
        form.set_iteration(iteration as i32);
        form.set_iteration_text(iteration.to_string().into());
        form.set_mod_check(self.mod_check);
    }
}

// ===========================================================================
// IF MESSAGE — EditIfMessageForm / IfMessageCommand
// ===========================================================================

/// `EditIfMessageForm` field state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IfMessageDraft {
    pub message_text: String,
}

impl IfMessageDraft {
    /// `EditIfMessageForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::IfMessage(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            message_text: f.message_text,
        })
    }

    /// `SaveCommand` — `Trim()==""` rejected; the TRIMMED text stored.
    /// An untouched stored text keeps its padding/blank lines (or
    /// its whitespace-only spelling) verbatim — see
    /// [`message_text_to_store`].
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IfMessage(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let Some(message_text) = message_text_to_store(&prev.message_text, &self.message_text)
        else {
            return Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "message",
            });
        };
        reject_escaped_last_field_unrepresentable(&message_text)?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::IfMessage(IfMessageDialogFields {
            message_text,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// `btnTest_Click` — `EvaluateCondition` is the YES/NO prompt via the
    /// playback host (`PlayList.Host.ConfirmYesNo` in the specified).
    /// `None` when the command isn't an IF MESSAGE. `form` receives the
    /// `Control.Focus()` of a rejected save.
    pub fn test(
        &self,
        cmd: &SharedCommand,
        playback: &dyn PlaybackHost,
        hooks: &EditDialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_form_close(hooks);
            notify_reject_focus(form, hooks, &reject);
        }
        let EditDialogFields::IfMessage(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        Some(
            IfMessageCommand {
                message_text: f.message_text,
            }
            .eval_condition(playback),
        )
    }

    pub fn from_form(form: &EditIfMessageForm) -> Self {
        Self {
            message_text: form.get_message_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditIfMessageForm) {
        form.set_message_text(self.message_text.as_str().into());
    }
}

// ===========================================================================
// LABEL — EditLabelForm / LabelCommand
// ===========================================================================

/// `EditLabelForm` field state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LabelDraft {
    pub label_name: String,
}

impl LabelDraft {
    /// `EditLabelForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Label(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            label_name: f.label_name,
        })
    }

    /// `SaveCommand` — `Trim()==""` rejected; the TRIMMED name stored.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Label(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let label = preserved_trimmed_field(&prev.label_name, &self.label_name);
        if label.normalized.is_empty()
            && !untouched_whitespace_single_line(&prev.label_name, &self.label_name)
        {
            return Err(DialogReject::MessageFocused {
                text: INVALID_LABEL_MESSAGE,
                focus: "label",
            });
        }
        // No separator check: LABEL is a prefix field (never
        // split) and GOTO's re-joined last field can reference
        // any spelling, so the pair stays matchable — except a
        // trailing NUL: the prefix payload is written raw with
        // no sacrificial shield, so it is still at the line
        // boundary the loader strips padding from (the trim
        // above can expose one from "abc\0 ").
        if label.needs_representability_check() {
            reject_field_line_break(
                self.label_name.trim(),
                "This label name contains a line break, which the macro file format cannot store — the name would change when the macro is saved and reloaded, and GOTO jumps to it would no longer match. Please remove the line break.",
                "label",
            )?;
            reject_trailing_nul(&label.stored)?;
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::Label(LabelDialogFields {
            label_name: label.stored,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditLabelForm) -> Self {
        Self {
            label_name: form.get_label_name().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditLabelForm) {
        form.set_label_name(self.label_name.as_str().into());
    }
}

// ===========================================================================
// MESSAGE BOX — EditMessageBoxForm / MessageBoxCommand
// ===========================================================================

/// `EditMessageBoxForm` field state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MessageBoxDraft {
    pub message_text: String,
}

impl MessageBoxDraft {
    /// `EditMessageBoxForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::MessageBox(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            message_text: f.message_text,
        })
    }

    /// `SaveCommand` — `Trim()==""` rejected; the TRIMMED text stored.
    /// An untouched stored text keeps its padding/blank lines (or
    /// its whitespace-only spelling) verbatim — see
    /// [`message_text_to_store`].
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::MessageBox(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let Some(message_text) = message_text_to_store(&prev.message_text, &self.message_text)
        else {
            return Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "message",
            });
        };
        reject_escaped_last_field_unrepresentable(&message_text)?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::MessageBox(MessageBoxDialogFields {
            message_text,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditMessageBoxForm) -> Self {
        Self {
            message_text: form.get_message_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditMessageBoxForm) {
        form.set_message_text(self.message_text.as_str().into());
    }
}

// ===========================================================================
// PLAY MACRO — EditPlayMacroForm / PlayMacroCommand
// ===========================================================================

/// `EditPlayMacroForm` field state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlayMacroDraft {
    pub path: String,
}

impl PlayMacroDraft {
    /// `EditPlayMacroForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::PlayMacro(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self { path: f.filename })
    }

    /// `SaveCommand` — blank path rejected, then length > 256
    /// rejected with the long-path text. A quoted "copy as path"
    /// spelling / stray surrounding spaces strip first
    /// (`path_field_text`), so the length gate measures the
    /// normalised spelling the user sees; an untouched stored
    /// spelling (CR/LF, padding) is kept verbatim instead.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::PlayMacro(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let path = preserved_path_field(&prev.filename, &self.path);
        if path.normalized.is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "path",
            });
        }
        // The length gate counts UTF-16 code units —
        // `encode_utf16().count()` matches exactly (a `chars().count()`
        // would under-count non-BMP text).
        if path.normalized.encode_utf16().count() > PLAY_MACRO_PATH_MAX {
            return Err(DialogReject::MessageFocused {
                text: PLAY_MACRO_PATH_TOO_LONG_MESSAGE,
                focus: "path",
            });
        }
        if path.needs_representability_check() {
            reject_path_line_break(&self.path, "path")?;
        }
        // No separator check: PLAY MACRO is a raw last field
        // whose loader re-joins the tail, and the writer's
        // sacrificial suffix carries a trailing " :" / lone ":".
        // A NUL anywhere in the path is refused, though — it
        // round-trips in the file (the writer shields even a
        // trailing one), but no filesystem allows one in a file
        // name, so
        // the child could never be opened and playback inlined
        // nothing silently, exactly like a missing optional
        // child. Like the caption NUL check this runs even for a
        // preserved stored value: a stored path carrying both a
        // NUL and a spelling the field cannot hold (CR/LF,
        // padding, quotes) normalises differently from its
        // stored form, which used to skip the gated check and
        // keep the unopenable value on an untouched OK
        // (or an edit to nothing else — this dialog has no other
        // field). A preserved line break or tab alone stays
        // accepted: both are legal file-name characters.
        if path.stored.contains('\0') {
            return Err(DialogReject::Message(
                "This path cannot contain a NUL character — no file can be opened with one in its path, so the macro it names would never play. Please remove it.",
            ));
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
            filename: path.stored,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditPlayMacroForm) -> Self {
        Self {
            path: form.get_path().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditPlayMacroForm) {
        form.set_path(self.path.as_str().into());
    }
}

// ===========================================================================
// RAS / DIAL-UP — EditRasForm / RasCommand
// ===========================================================================

/// Port of `IniHelper.EnumSections` + `RASHelper.GetRASConnectionsFromFile`
/// — the `EditRasForm_Load` source of `lstRASConnections` entries.
///
/// The `EnumSections` is a P/Invoke over `GetPrivateProfileStringW`
/// with NULL app/key: the API writes every INI section name
/// `\0`-separated with a trailing `\0` into a 64 KiB buffer, and the specified
/// `Split('\0')` + `RemoveRange(count - 2, 2)` trims the tail. The
/// observable result is reproduced here directly: section headers
/// `[name]` in file order.
///
/// Windows INI quirks mirrored:
/// - a section header is `[` + name + `]`; leading whitespace before `[`,
///   whitespace around the name, and any trailing text after `]` are
///   ignored;
/// - `;` and `#` comment lines, blank lines, and `key=value` pairs carry
///   no section;
/// - section names compare case-insensitively and the Windows parser
///   merges duplicate sections, so each name is listed once (first
///   spelling wins);
/// - the W API accepts ANSI and Unicode profiles; a UTF-16 BOM selects
///   the UTF-16 decode, otherwise the bytes are taken as ANSI/UTF-8.
/// - a missing/unreadable file yields an empty list (the specified would
///   enumerate the empty default string to nothing).
mod ras_pbk {
    use std::path::{Path, PathBuf};

    /// Decode a profile file the way `GetPrivateProfileStringW` accepts
    /// it: UTF-16LE/BE with BOM, otherwise ANSI (approximated as UTF-8
    /// lossy — pbk files are ASCII in practice).
    pub fn decode_profile(bytes: &[u8]) -> String {
        if bytes.starts_with(&[0xFF, 0xFE]) {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else if bytes.starts_with(&[0xFE, 0xFF]) {
            let units: Vec<u16> = bytes[2..]
                .chunks_exact(2)
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    /// The observable result of `IniHelper.EnumSections` on profile text:
    /// ordered, case-insensitively unique section names.
    pub fn enum_sections(text: &str) -> Vec<String> {
        let mut sections: Vec<String> = Vec::new();
        // ASCII-lowercased names already kept. `eq_ignore_ascii_case`
        // against every kept section is quadratic on a stuffed
        // phonebook (hundreds of thousands of tiny sections inside
        // the read cap), stalling the dialog open; the set keeps
        // the same first-spelling-wins verdict in linear time.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for raw in text.lines() {
            let line = raw.trim_start_matches([' ', '\t']);
            let Some(rest) = line.strip_prefix('[') else {
                continue; // comments (`;`/`#`), keys, blanks
            };
            let end = rest.find(']').unwrap_or(rest.len());
            let name = rest[..end].trim();
            if name.is_empty() {
                continue;
            }
            // Windows merges duplicate sections case-insensitively.
            if seen.insert(name.to_ascii_lowercase()) {
                sections.push(name.to_string());
            }
        }
        sections
    }

    /// Most phonebook bytes [`enum_sections_file`] retains. A real
    /// `rasphone.pbk` entry is a few KiB of key lines, so 4 MiB
    /// covers well over a thousand connections; the cap only
    /// bites a huge/corrupt/stuffed file, which must not be
    /// loaded whole (or OOM the app) when `EditRasForm` opens.
    pub const PBK_MAX_BYTES: usize = 4 * 1024 * 1024;

    /// `IniHelper.EnumSections(path)` — missing/unreadable file -> empty.
    /// Bounded like the theme/autostart readers: only regular
    /// files are read (a FIFO, device or socket at the phonebook
    /// path, or symlinked there, would block on open or stream
    /// without end, hanging the dialog; metadata follows symlinks
    /// without opening, so it rejects those up front, with the
    /// same empty verdict as a missing file). A file past the cap
    /// keeps its prefix with the partial final line dropped, so
    /// sections inside the cap still list and a truncated name
    /// never parses as a complete one; the combo stays editable
    /// for anything past the cap.
    pub fn enum_sections_file(path: &Path) -> Vec<String> {
        use std::io::Read as _;
        let Ok(metadata) = std::fs::metadata(path) else {
            return Vec::new();
        };
        if !metadata.is_file() {
            return Vec::new();
        }
        let Ok(file) = std::fs::File::open(path) else {
            return Vec::new();
        };
        let mut bytes = Vec::new();
        // One byte past the cap distinguishes "exactly cap" from
        // "truncated" without reading the rest of a huge file
        // (or one still growing after the metadata check).
        if file
            .take((PBK_MAX_BYTES as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .is_err()
        {
            return Vec::new();
        }
        let truncated = bytes.len() > PBK_MAX_BYTES;
        if truncated {
            bytes.truncate(PBK_MAX_BYTES);
        }
        let mut text = decode_profile(&bytes);
        if truncated && !text.ends_with('\n') {
            // Drop the partial final line at the cut (in text
            // space, so UTF-16 profiles truncate the same way).
            match text.rfind('\n') {
                Some(last_newline) => text.truncate(last_newline + 1),
                None => text.clear(),
            }
        }
        enum_sections(&text)
    }

    /// An environment-rooted base directory, or `None` when the
    /// value is unset, empty or relative: joining the pbk suffix
    /// onto a relative `HOME`/`APPDATA`/`XDG_CONFIG_HOME` would
    /// probe under whatever directory the app was launched from,
    /// where a stray `rasphone.pbk` could inject connection names
    /// (the same rule the base-dir lookups apply).
    pub(super) fn absolute_env_dir(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
        value.map(PathBuf::from).filter(|p| p.is_absolute())
    }

    /// The two pbk locations `GetRASConnectionsFromFile` enumerates, in
    /// the specified order: `SHGetSpecialFolderPath(CSIDL_COMMON_APPDATA)` first,
    /// then `Environment.SpecialFolder.ApplicationData`.
    ///
    /// On Windows these are `%ProgramData%` (CSIDL_COMMON_APPDATA = 35)
    /// and `%APPDATA%`. The specified behaviour is Windows-only; the non-Windows
    /// arms are documented approximations using each platform's
    /// roaming/common config roots:
    /// - macOS: `/Library/Application Support` (common) then
    ///   `~/Library/Application Support` (per-user);
    /// - other Unix: first `$XDG_CONFIG_DIRS` entry (default
    ///   `/etc/xdg`, common) then `$XDG_CONFIG_HOME`/`~/.config`.
    fn pbk_paths() -> Vec<PathBuf> {
        let rel = Path::new("Microsoft")
            .join("Network")
            .join("Connections")
            .join("Pbk")
            .join("rasphone.pbk");
        #[cfg(windows)]
        {
            let program_data = absolute_env_dir(std::env::var_os("ProgramData"))
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
            let appdata = absolute_env_dir(std::env::var_os("APPDATA")).or_else(|| {
                absolute_env_dir(std::env::var_os("USERPROFILE"))
                    .map(|u| u.join(r"AppData\Roaming"))
            })
                .unwrap_or_else(|| PathBuf::from(r"C:\Users\Default\AppData\Roaming"));
            vec![program_data.join(&rel), appdata.join(&rel)]
        }
        #[cfg(target_os = "macos")]
        {
            let mut paths = vec![PathBuf::from("/Library/Application Support").join(&rel)];
            if let Some(home) = absolute_env_dir(std::env::var_os("HOME")) {
                paths.push(home.join("Library").join("Application Support").join(&rel));
            }
            paths
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let common = std::env::var_os("XDG_CONFIG_DIRS")
                .and_then(|v| std::env::split_paths(&v).find(|d| d.is_absolute()))
                .unwrap_or_else(|| PathBuf::from("/etc/xdg"));
            let user = absolute_env_dir(std::env::var_os("XDG_CONFIG_HOME")).or_else(|| {
                absolute_env_dir(std::env::var_os("HOME")).map(|h| h.join(".config"))
            });
            let mut paths = vec![common.join(&rel)];
            if let Some(u) = user {
                paths.push(u.join(&rel));
            }
            paths
        }
        // No INI-profile convention on other targets — empty list.
        #[cfg(not(any(windows, unix)))]
        {
            Vec::new()
        }
    }

    /// `RASHelper.GetRASConnectionsFromFile` — concatenates the section
    /// names of both pbk locations (common first), dropping empties.
    /// `ComboBox.Sorted` ordering is applied by the caller.
    pub fn connections() -> Vec<String> {
        pbk_paths()
            .iter()
            .flat_map(|p| enum_sections_file(p))
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Connection names for `EditRasForm`'s `lstRASConnections` combo.
/// On Windows these are the `rasphone.pbk` sections (see [`ras_pbk`]);
/// on Linux/macOS the phonebook file never exists, so the list was
/// always empty even though playback connects through NetworkManager
/// / `scutil` — enumerate those instead (the same tools the backend
/// dials with), unioned with any pbk sections found.
pub fn ras_phonebook_connections() -> Vec<String> {
    let mut names = ras_pbk::connections();
    names.extend(native_vpn_connections());
    dedup_connection_names(names)
}

/// First spelling wins, case-insensitively — the same connection
/// can appear in both phonebook files, twice in the native
/// listing (NetworkManager names are not unique), or in both
/// sources, and the combo must not offer it twice.
fn dedup_connection_names(names: Vec<String>) -> Vec<String> {
    // Set-backed for the same reason as `ras_pbk::enum_sections`:
    // pairwise `eq_ignore_ascii_case` is quadratic on a stuffed
    // phonebook listing, stalling the dialog open.
    let mut unique: Vec<String> = Vec::with_capacity(names.len());
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(names.len());
    for name in names {
        if seen.insert(name.to_ascii_lowercase()) {
            unique.push(name);
        }
    }
    unique
}

/// VPN connection names from the platform tool playback uses:
/// `nmcli` on Linux, `scutil --nc list` on macOS. Empty when the
/// tool is missing or fails (the combo stays editable either way).
fn native_vpn_connections() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        capture_tool(&["nmcli", "-t", "-f", "NAME,TYPE", "connection", "show"])
            .map(|out| parse_nmcli_connections(&out))
            .unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        capture_tool(&["/usr/sbin/scutil", "--nc", "list"])
            .map(|out| parse_scutil_connections(&out))
            .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

/// Most listing output [`capture_tool`] retains. A real
/// connection list is a few KiB (thousands of connections stay
/// well under this); the cap only bites a misbehaving or
/// wrapper tool spewing stdout, which must not grow the
/// retained buffer without bound and OOM the app.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const CAPTURE_TOOL_MAX_RETAINED_BYTES: usize = 256 * 1024;

/// Run a short listing tool with a hard timeout so a wedged
/// NetworkManager/`scutil` cannot hang the dialog opening.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn capture_tool(argv: &[&str]) -> Option<String> {
    let (prog, args) = argv.split_first()?;
    let mut child = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout concurrently: reading it only after exit
    // deadlocks a tool whose listing exceeds the ~64 KiB pipe
    // buffer (thousands of connections) until the timeout kills
    // it and the combo comes up empty. The drained bytes live in
    // a shared buffer so collecting them after exit can be
    // bounded: joining the reader instead waits for pipe EOF,
    // which a grandchild that inherited stdout (an agent the
    // tool spawned) can delay arbitrarily after the tool itself
    // has exited — hanging the dialog opening past the timeout
    // this function exists to enforce.
    let stdout = child.stdout.take()?;
    // (retained bytes, whether anything was discarded past the
    // retention cap)
    let drained = std::sync::Arc::new(std::sync::Mutex::new((Vec::new(), false)));
    let drain_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let drained = std::sync::Arc::clone(&drained);
        let drain_done = std::sync::Arc::clone(&drain_done);
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut stdout = stdout;
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // Retain only up to the cap, but keep
                        // draining and discarding past it so a
                        // spewing tool never blocks on a full
                        // pipe (and a grandchild that inherited
                        // stdout cannot grow this buffer forever
                        // after the tool itself has exited).
                        let mut drained = drained.lock().unwrap_or_else(|e| e.into_inner());
                        let room = CAPTURE_TOOL_MAX_RETAINED_BYTES.saturating_sub(drained.0.len());
                        if n > room {
                            drained.1 = true;
                        }
                        drained.0.extend_from_slice(&chunk[..room.min(n)]);
                    }
                }
            }
            drain_done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                // Bounded grace for output still in flight; a
                // grandchild holding stdout open must not stall
                // the dialog (see above). Whatever arrived by
                // then is the listing.
                let grace = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while std::time::Instant::now() < grace
                    && !drain_done.load(std::sync::atomic::Ordering::Relaxed)
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let drained = drained.lock().unwrap_or_else(|e| e.into_inner());
                let (out, truncated) = &*drained;
                // When the cap cut the listing, the final line
                // is incomplete (possibly mid-UTF-8): drop it
                // rather than let a parser read a truncated
                // name as a real connection.
                let out: &[u8] = if *truncated {
                    match out.iter().rposition(|&b| b == b'\n') {
                        Some(end) => &out[..=end],
                        None => &[],
                    }
                } else {
                    out
                };
                return Some(String::from_utf8_lossy(out).into_owned());
            }
            Ok(Some(_)) => return None,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Parse `nmcli -t -f NAME,TYPE connection show` terse output,
/// keeping the dial-up/VPN connection types (`vpn`, `wireguard`,
/// plus the `pppoe`/`gsm`/`cdma` dial-up types the Windows
/// phonebook and macOS PPP listings include) — the ones
/// `RASCONNECT` can meaningfully activate. Terse mode escapes
/// `:` and `\` inside values with a backslash; the type field
/// never contains either, so the last `:` is the separator.
#[cfg(any(target_os = "linux", test))]
fn parse_nmcli_connections(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|line| {
            let (name, kind) = line.rsplit_once(':')?;
            if !matches!(kind.trim(), "vpn" | "wireguard" | "pppoe" | "gsm" | "cdma") {
                return None;
            }
            let mut unescaped = String::with_capacity(name.len());
            let mut chars = name.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        unescaped.push(next);
                    }
                } else {
                    unescaped.push(c);
                }
            }
            (!unescaped.is_empty()).then_some(unescaped)
        })
        .collect()
}

/// Parse `scutil --nc list` output: one service per line, the name
/// in double quotes before the trailing `[VPN:...]`/`[PPP:...]`
/// bracket, e.g. `* (Disconnected)   <uuid>   VPN (com.apple...)
/// "Office VPN" [VPN:com.apple...]`. The header line has no quotes.
#[cfg(any(target_os = "macos", test))]
fn parse_scutil_connections(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|line| {
            let start = line.find('"')? + 1;
            let rest = &line[start..];
            let end = match rest.rfind("\" [") {
                Some(i) => i,
                None => rest.rfind('"')?,
            };
            let name = &rest[..end];
            (!name.is_empty()).then(|| name.to_string())
        })
        .collect()
}

/// `EditRasForm` field state. `connection_index` mirrors the combo
/// selection; `SaveCommand` stores the combo TEXT only.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RasDraft {
    pub connection_name: String,
    pub connection_index: i32,
}

impl RasDraft {
    /// `EditRasForm_Load` — `ras_values` are the entries the shell
    /// collected via [`ras_phonebook_connections`] (the specified
    /// `RASHelper.GetRASConnectionsFromFile` pbk sections).
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Ras(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            connection_name: f.connection_name,
            connection_index: -1,
        })
    }

    /// `SaveCommand` — the combo text stored verbatim; a blank name
    /// rejects (it dials nothing at playback, and every other
    /// name/path dialog gates blank input the same way). Blank is
    /// the shared engine gate, not a plain trim: a name of only
    /// zero-width / bidi-control / blank-placeholder chars renders
    /// as an empty field and names no connection, so saving it
    /// would store a dial playback errors on.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Ras(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let name = preserved_text_field(&prev.connection_name, &self.connection_name);
        if window_caption_is_blank(&name.normalized) {
            return Err(DialogReject::Message("Enter a connection name please"));
        }
        if name.needs_representability_check() {
            reject_field_line_break(
                &self.connection_name,
                "This connection name contains a line break, which the macro file format cannot store — the name would change when the macro is saved and reloaded, dialing a different connection. Please remove the line break or choose a different connection.",
                "connection",
            )?;
        }
        // No separator check: RASCONNECT is a raw last field
        // whose loader re-joins the tail, so a connection name
        // containing " : " reloads exactly.
        // A NUL anywhere in the name is refused: it round-trips
        // in the file (the writer shields even a trailing one),
        // but no connection can carry one in its name, so the
        // dial could only error at playback. Ungated like the
        // path dialogs: a stored NUL combined with a spelling
        // the field cannot hold (CR/LF, padding) normalises
        // differently from its stored form and would skip a
        // gated check, keeping the unusable value on an
        // untouched OK.
        if name.stored.contains('\0') {
            return Err(DialogReject::Message(
                "This connection name cannot contain a NUL character — no connection can be dialed with one in its name. Please remove it.",
            ));
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::Ras(RasDialogFields {
            connection_name: name.stored,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// ComboBox preselection on dialog load: index of the item
    /// matching the stored connection name, or -1 when no listed
    /// connection carries it. The match must be EXACT: the dial
    /// backends pass the stored name verbatim to tools that look
    /// connections up by exact name (`nmcli connection up id
    /// <name>`, `scutil --nc start <name>`), and the combo syncs
    /// its text from the preselected index, so a case-insensitive
    /// preselect would silently rewrite a stored spelling that
    /// dials nothing into the listed one on a no-op OK.
    pub fn preselect(&mut self, values: &[String]) {
        self.connection_index = values
            .iter()
            .position(|v| v == &self.connection_name)
            .map(|i| i as i32)
            .unwrap_or(-1);
    }

    pub fn from_form(form: &EditRasForm) -> Self {
        Self {
            connection_name: form.get_connection_name().to_string(),
            connection_index: form.get_connection_index(),
        }
    }

    pub fn apply_to_form(&self, form: &EditRasForm) {
        form.set_connection_name(self.connection_name.as_str().into());
        form.set_connection_index(self.connection_index);
    }
}

// ===========================================================================
// REPEAT — EditRepeatForm / RepeatCommand
// ===========================================================================

/// `EditRepeatForm` field state. `repeat_mode` is the Slint radio code:
/// 0 number-of-times, 1 prompt, 2 clipboard, 3 random.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepeatDraft {
    pub repeat_mode: i32,
    pub repeat_count: i64,
    /// Verbatim `WinSpinInt` texts (E1) — see
    /// [`IfCurIterDraft::iteration_text`].
    pub repeat_count_text: String,
    pub prompt_text: String,
    pub random_upper_limit: i64,
    pub random_upper_limit_text: String,
}

impl RepeatDraft {
    /// `EditRepeatForm_Load` — a hand-edited file can carry several
    /// mode flags at once, but playback resolves exactly one, in
    /// prompt > clipboard > random order. Show that effective mode:
    /// picking a different radio here made the dialog describe a
    /// mode playback never runs, and an unchanged OK then silently
    /// rewrote the command to that other mode. While that radio
    /// stays selected, [`RepeatDraft::apply`] keeps the stored
    /// flag combination verbatim instead of clearing the flags
    /// the radio group cannot show.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Repeat(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        let repeat_mode = if f.prompt_number_repeats {
            1
        } else if f.clipboard_number_repeats {
            2
        } else if f.random_number_repeats {
            3
        } else {
            0
        };
        let repeat_count = f.repeat_count.clamp(0, REPEAT_COUNT_MAX);
        let random_upper_limit = f.random_repeats_upper_limit.clamp(0, REPEAT_UPPER_MAX);
        Some(Self {
            repeat_mode,
            repeat_count,
            repeat_count_text: repeat_count.to_string(),
            prompt_text: f.prompt_text,
            random_upper_limit,
            random_upper_limit_text: random_upper_limit.to_string(),
        })
    }

    /// `SaveCommand` — `(rbNumber && count=="0") || (rbRandom &&
    /// upper=="0")` rejected; all six serialized fields stored (the
    /// engine accessor reproduces the specified property-write order, so a
    /// dynamic mode zeroes `RepeatCount` exactly like the setters).
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Repeat(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // Only the ACTIVE mode's spin field is validated: the other is
        // disabled in the form, and rejecting on its text would wedge
        // OK on a field the user can't edit (E4 principle). Inactive
        // values keep the widget-synced int.
        //
        // A stored count/limit outside the spin range loads clamped
        // for display, but the loader accepts such values and
        // playback honours them as stored (a random upper of -1
        // draws 0). While the field still holds exactly that
        // clamped display, OK keeps the stored value instead of
        // silently rewriting it to the bound — the inactive limit
        // included, so editing only the prompt text cannot clamp
        // it either, like the IF ITERATION / WAIT timeout
        // preservation. Edited text parses and clamps as before.
        let repeat_count = if self.repeat_mode == 0 {
            if !(0..=REPEAT_COUNT_MAX).contains(&prev.repeat_count)
                && self.repeat_count_text
                    == prev.repeat_count.clamp(0, REPEAT_COUNT_MAX).to_string()
            {
                prev.repeat_count
            } else {
                crate::dialogs_edit1::parse_clamped(
                    &self.repeat_count_text,
                    0,
                    REPEAT_COUNT_MAX,
                    "Number of times to repeat",
                )?
            }
        } else if !(0..=REPEAT_COUNT_MAX).contains(&prev.repeat_count)
            && self.repeat_count == prev.repeat_count.clamp(0, REPEAT_COUNT_MAX)
        {
            prev.repeat_count
        } else {
            self.repeat_count
        };
        let random_upper_limit = if self.repeat_mode == 3 {
            if !(0..=REPEAT_UPPER_MAX).contains(&prev.random_repeats_upper_limit)
                && self.random_upper_limit_text
                    == prev
                        .random_repeats_upper_limit
                        .clamp(0, REPEAT_UPPER_MAX)
                        .to_string()
            {
                prev.random_repeats_upper_limit
            } else {
                crate::dialogs_edit1::parse_clamped(
                    &self.random_upper_limit_text,
                    0,
                    REPEAT_UPPER_MAX,
                    "Random repeat upper limit",
                )?
            }
        } else if !(0..=REPEAT_UPPER_MAX).contains(&prev.random_repeats_upper_limit)
            && self.random_upper_limit == prev.random_repeats_upper_limit.clamp(0, REPEAT_UPPER_MAX)
        {
            prev.random_repeats_upper_limit
        } else {
            self.random_upper_limit
        };
        // The radio group shows only the effective mode playback
        // resolves (prompt > clipboard > random).
        let prev_effective_mode = if prev.prompt_number_repeats {
            1
        } else if prev.clipboard_number_repeats {
            2
        } else if prev.random_number_repeats {
            3
        } else {
            0
        };
        // A stored 0 in the mode playback already resolves is a
        // real loop (zero iterations; a random draw of 0), and a
        // stored negative already survives untouched above.
        // While its field still shows the loaded "0", keeping it
        // must not wedge OK — or a sibling prompt-text edit —
        // into rewriting it to a different loop, like the stored
        // INCREMENT CLIPBOARD 0. Switching into a zero mode from
        // another stored mode, or typing a zero spelling, is a
        // newly entered zero and still rejects below.
        let stored_zero_kept = (self.repeat_mode == 0
            && prev_effective_mode == 0
            && prev.repeat_count == 0
            && self.repeat_count_text == "0")
            || (self.repeat_mode == 3
                && prev_effective_mode == 3
                && prev.random_repeats_upper_limit == 0
                && self.random_upper_limit_text == "0");
        // Zero gate on the PARSED value: checking the raw text
        // (`Text == "0"`) let "0.0"/"00"/" 0 "/"-5" slip through and
        // store 0 — the exact value the gate exists to reject.
        if !stored_zero_kept
            && ((self.repeat_mode == 0 && repeat_count == 0)
                || (self.repeat_mode == 3 && random_upper_limit == 0))
        {
            // C# focuses txtRepeatCount for rbNumber and
            // txtRandomRepeatNumberUpperLimit for rbRandom.
            return Err(DialogReject::MessageFocused {
                text: INVALID_REPEAT_NUMBER_MESSAGE,
                focus: if self.repeat_mode == 3 {
                    "upper"
                } else {
                    "count"
                },
            });
        }
        // A stored combination of several flags cannot be
        // displayed by the radio group. While the selected radio
        // still names the stored effective mode, keep the stored
        // flags verbatim: writing back only the shown mode
        // silently cleared the others on an untouched OK (or one
        // editing only the prompt text), dirtying a no-op edit
        // and losing them with no undo entry, like the other
        // dialogs' out-of-range preservation. Picking a different
        // radio opts back into the single-mode write.
        let (prompt_number_repeats, clipboard_number_repeats, random_number_repeats) =
            if self.repeat_mode == prev_effective_mode {
                (
                    prev.prompt_number_repeats,
                    prev.clipboard_number_repeats,
                    prev.random_number_repeats,
                )
            } else {
                (
                    self.repeat_mode == 1,
                    self.repeat_mode == 2,
                    self.repeat_mode == 3,
                )
            };
        // Prompt text is a raw middle field: a prompt tail
        // mimicking the random flag/upper limit pair corrupts
        // it (and flips the mode) on reload, whatever mode is
        // active when OK is pressed. A trailing " :" reloads
        // exact at the default random tail and at a canonical
        // one, judged on the flag actually written, which a
        // preserved stored combination may keep set under
        // another effective mode.
        let prompt = preserved_text_field(&prev.prompt_text, &self.prompt_text);
        if prompt.needs_representability_check() {
            reject_field_line_break(
                &self.prompt_text,
                "This prompt contains a line break, which the macro file format cannot store — the prompt would change when the macro is saved and reloaded. Please remove the line break.",
                "prompt",
            )?;
            reject_repeat_prompt_unrepresentable(
                &prompt.stored,
                random_number_repeats,
                random_upper_limit,
            )?;
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::Repeat(RepeatDialogFields {
            repeat_count,
            prompt_number_repeats,
            clipboard_number_repeats,
            prompt_text: prompt.stored,
            random_number_repeats,
            random_repeats_upper_limit: random_upper_limit,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditRepeatForm) -> Self {
        Self {
            repeat_mode: form.get_repeat_mode(),
            repeat_count: form.get_repeat_count() as i64,
            repeat_count_text: form.get_repeat_count_text().to_string(),
            prompt_text: form.get_prompt_text().to_string(),
            random_upper_limit: form.get_random_upper_limit() as i64,
            random_upper_limit_text: form.get_random_upper_limit_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditRepeatForm) {
        form.set_repeat_mode(self.repeat_mode);
        let repeat_count = self.repeat_count.clamp(0, REPEAT_COUNT_MAX);
        form.set_repeat_count(repeat_count as i32);
        form.set_repeat_count_text(repeat_count.to_string().into());
        form.set_prompt_text(self.prompt_text.as_str().into());
        let random_upper_limit = self.random_upper_limit.clamp(0, REPEAT_UPPER_MAX);
        form.set_random_upper_limit(random_upper_limit as i32);
        form.set_random_upper_limit_text(random_upper_limit.to_string().into());
    }
}

// ===========================================================================
// SHUTDOWN — EditShutdownForm / ShutdownCommand
// ===========================================================================

/// `EditShutdownForm` field state. `shut_index` is the combo
/// `SelectedIndex` (0..=3); the stored `ShutType` is `index + 1`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownDraft {
    pub shut_index: i32,
}

impl ShutdownDraft {
    /// `EditShutdownForm_Load` — `SelectedIndex = ShutType - 1`
    /// for the representable discriminants 1..=4. A stored value
    /// outside 0..=4 (hand-edited file; the loader carries it
    /// verbatim and playback treats it as inert) shows the empty
    /// selection instead of clamping onto the nearest item:
    /// clamping 9 onto the last item displayed Lock for an inert
    /// line, and the matching write-back turned it into a real
    /// lock command on an untouched OK.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Shutdown(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            shut_index: if (1..=SHUTDOWN_INDEX_MAX + 1).contains(&f.shut_type) {
                f.shut_type - 1
            } else {
                -1
            },
        })
    }

    /// `SaveCommand` — `ShutType = SelectedIndex + 1`; an empty selection
    /// (-1) stores 0 exactly like the specified arithmetic. Combo text edits
    /// are ignored (the specified `DropDownList` is non-editable).
    /// The one exception is the untouched empty selection load
    /// shows for a stored value outside 0..=4: OK keeps that
    /// stored value verbatim, like the other edit dialogs'
    /// out-of-range preservation, instead of rewriting it to 0
    /// (dirtying a no-op edit and losing the value with no undo
    /// entry). Picking an item opts back into the write above.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Shutdown(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let shut_type =
            if self.shut_index == -1 && !(0..=SHUTDOWN_INDEX_MAX + 1).contains(&prev.shut_type) {
                prev.shut_type
            } else {
                self.shut_index.saturating_add(1)
            };
        cmd.apply_edit_dialog_fields(&EditDialogFields::Shutdown(ShutdownDialogFields {
            shut_type,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditShutdownForm) -> Self {
        Self {
            shut_index: form.get_shut_index(),
        }
    }

    pub fn apply_to_form(&self, form: &EditShutdownForm) {
        form.set_shut_index(self.shut_index);
    }
}

// ===========================================================================
// OPEN URL — EditURLForm / UrlCommand
// ===========================================================================

/// `EditURLForm` field state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UrlDraft {
    pub url: String,
}

impl UrlDraft {
    /// `EditURLForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Url(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self { url: f.url })
    }

    /// `SaveCommand` — only an `http://`/`https://` web address
    /// with something after the scheme is stored. The specified
    /// check was a bare `"http"` substring search, which also
    /// accepted `file:///…?http`, protocol-handler spellings like
    /// `ms-…:?http`, a bare `http`, and control characters a
    /// browser strips while parsing (a tab before `@` silently
    /// changes the host) — none of which is the web address this
    /// dialog asks for, so those reject with the same message.
    /// The scheme match stays case-sensitive (`HTTP://…` rejects,
    /// as before). A quoted/padded paste spelling strips first
    /// (`path_field_text`, the same rule playback unwraps for
    /// macros already saved that way), so the stored URL is the
    /// clean one instead of the dirty spelling showing in the
    /// list/dialog; a quote inside the URL is data and stays.
    /// An untouched stored target playback dispatches as-is (a
    /// handler scheme, a local path, an environment spelling, an
    /// upper-case scheme — all reachable in a hand-edited or
    /// shared macro file, and all Test-launchable from this very
    /// dialog) survives OK verbatim instead of trapping the user
    /// into rewriting it as a web address or cancelling; only a
    /// target this OK introduces must be the web address above.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Url(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // Validate the normalised spelling the user sees; an
        // untouched stored spelling the field cannot hold
        // (CR/LF, padding, quotes) is kept verbatim instead of
        // becoming the mangled address, and playback's own
        // control-character guard still applies to it.
        let field = preserved_path_field(&prev.url, &self.url);
        let url = &field.normalized;
        let rest = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"));
        // Something after the scheme is not enough: the authority
        // must name a host a browser can open. `https://?q=1`,
        // `https://:8080/`, `https://user@/` and a host with a
        // space in it were stored as valid and only failed at
        // playback, as did a non-numeric or out-of-range port.
        // So was a host — or one DNS label of it — made only of
        // blank-looking chars (the braille blank, a zero-width
        // space, a soft hyphen, a Hangul filler): it renders as
        // an empty host, like the blank caption the window
        // dialogs reject, and IDNA mapping drops the ignorable
        // chars and disallows the rest, leaving an empty label
        // no browser can open. The percent-encoded spelling of
        // the same host (`%E2%80%8B.example`, `%20.example`)
        // decoded to that empty label in the browser while
        // looking like a named host in the field, and a
        // blank-looking user name (literal or encoded) hid that
        // credentials were being sent at all, so both are judged
        // after percent-decoding, like the browser judges them.
        // The same decoding exposes forbidden host punctuation:
        // a browser refuses `< > ^ |` in a host literally, and
        // the encoded authority delimiters (`%23`, `%2F`,
        // `%3A`, `%40`, …) decode to chars no host may carry,
        // as do the fullwidth/small forms IDNA maps onto that
        // punctuation. The same goes for the compatibility-
        // mapped forms UTS46 rewrites onto a different host
        // (fullwidth "example" opens `example.com`, a circled
        // letter opens the plain letter, halfwidth katakana
        // opens the fullwidth label; only the dot separators
        // stay), for the casefold-only mappings NFKC leaves
        // stable (ᾳ opens αι, ᲀ opens в; pure case folding
        // stays), and for
        // chars IDNA rejects or silently strips anywhere in a
        // label (bidi controls,
        // private use, U+FFFD, tag chars; soft hyphen, ZWSP,
        // BOM and the other ignored format chars), and for
        // ZWNJ/ZWJ outside their IDNA contexts — the Persian
        // and Indic spellings stay valid, as does a combining
        // mark with a base in its label; a label starting with
        // a combining mark has no base and IDNA refuses it, so
        // that rejects too. So do an unassigned code point
        // (category Cn — no character for IDNA to map) and a
        // label breaking the IDNA bidi rule: one carrying a
        // right-to-left letter or an Arabic-Indic digit must
        // start with the RTL letter, must not mix European
        // and Arabic-Indic digits or carry a left-to-right
        // letter, and must end with an RTL letter, a digit or
        // a mark. Spaces later in the address
        // (path/query) stay accepted, as do real
        // userinfo, empty userinfo
        // (browsers normalise the bare `@` away and keep a
        // `:pass@` password, so nothing is hidden or lost), an
        // empty port and a bracketed IPv6 host. A bracketed
        // host is judged as a browser judges it: handed
        // straight to the IPv6 parser, with no percent-decoding
        // first and no zone identifier or IPvFuture form, so a
        // bracketed domain/IPv4 address or a malformed IPv6
        // address rejects here instead of at playback.
        fn authority_names_a_host(rest: &str) -> bool {
            // Strict percent-decoding: a malformed escape or
            // non-UTF-8 bytes name no host in a browser. Real
            // encoded chars (an ASCII letter, an IDN label)
            // decode to the host the browser opens.
            fn percent_decode(text: &str) -> Option<String> {
                let bytes = text.as_bytes();
                let mut decoded = Vec::with_capacity(bytes.len());
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i] == b'%' {
                        let hex = bytes.get(i + 1..i + 3)?;
                        if !hex.iter().all(u8::is_ascii_hexdigit) {
                            return None;
                        }
                        let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16)
                            .ok()?;
                        decoded.push(value);
                        i += 3;
                    } else {
                        decoded.push(bytes[i]);
                        i += 1;
                    }
                }
                String::from_utf8(decoded).ok()
            }
            // The shared blank gate, plus a decoded NUL (the
            // gate leaves a lone NUL to its dedicated paths,
            // which an encoded host/user name does not have).
            fn names_nothing(text: &str) -> bool {
                !text.is_empty() && window_caption_is_blank(&text.replace('\0', ""))
            }
            // Punctuation no host may carry once decoded (the
            // browser's forbidden host/domain set), plus the
            // fullwidth and small forms IDNA maps onto it.
            // Punctuation browsers do allow in a host
            // (underscore, braces, backtick, …) is not listed.
            // Bracketed hosts never reach this check: they are
            // IPv6 literals, judged by the IPv6 parser below.
            fn has_forbidden_host_punctuation(host: &str) -> bool {
                host.chars().any(|c| match c {
                    '#' | '%' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^'
                    | '|' => true,
                    '\u{FF03}' | '\u{FF05}' | '\u{FF0F}' | '\u{FF1A}' | '\u{FF1C}' | '\u{FF1E}'
                    | '\u{FF1F}' | '\u{FF20}' | '\u{FF3B}' | '\u{FF3C}' | '\u{FF3D}'
                    | '\u{FF3E}' | '\u{FF5C}' => true,
                    '\u{FE55}' | '\u{FE56}' | '\u{FE5F}' | '\u{FE64}' | '\u{FE65}' | '\u{FE67}'
                    | '\u{FE68}' | '\u{FE6A}' | '\u{FE6B}' => true,
                    _ => false,
                })
            }
            // Chars IDNA processing rejects outright or silently
            // strips from a host, anywhere in a label (the
            // blank-label check below only caught a label made
            // of nothing else), plus the fullwidth ASCII
            // variants UTS46 maps onto a different (ASCII)
            // host: the bidi controls/marks, private
            // use, U+FFFD and the other specials, tag chars and
            // noncharacters name no host a browser can open,
            // while the ignored format chars (soft hyphen,
            // zero-width space, BOM, grapheme/word joiner,
            // Hangul/Khmer/Mongolian fillers, variation
            // selectors, shorthand/musical format controls) are
            // dropped, so the browser opens a different host
            // than the one typed (`ex<soft hyphen>ample.com`
            // opens `example.com`). ZWNJ/ZWJ are the exception:
            // they are real IDN spelling in the contexts IDNA
            // allows — ZWNJ between Arabic-/Syriac-script
            // letters (the Persian label) and either joiner
            // after a virama (Indic conjuncts, the label-final
            // Malayalam chillu) — and reject elsewhere, as a
            // browser rejects them.
            fn has_idna_mapped_or_disallowed_host_char(host: &str) -> bool {
                fn is_virama(c: char) -> bool {
                    // Canonical combining class 9 (virama).
                    matches!(
                        c,
                        '\u{94D}'
                            | '\u{9CD}'
                            | '\u{A4D}'
                            | '\u{ACD}'
                            | '\u{B4D}'
                            | '\u{BCD}'
                            | '\u{C4D}'
                            | '\u{CCD}'
                            | '\u{D3B}'..='\u{D3C}'
                            | '\u{D4D}'
                            | '\u{DCA}'
                            | '\u{E3A}'
                            | '\u{EBA}'
                            | '\u{F84}'
                            | '\u{1039}'..='\u{103A}'
                            | '\u{1714}'..='\u{1715}'
                            | '\u{1734}'
                            | '\u{17D2}'
                            | '\u{1A60}'
                            | '\u{1B44}'
                            | '\u{1BAA}'..='\u{1BAB}'
                            | '\u{1BF2}'..='\u{1BF3}'
                            | '\u{2D7F}'
                            | '\u{A806}'
                            | '\u{A82C}'
                            | '\u{A8C4}'
                            | '\u{A953}'
                            | '\u{A9C0}'
                            | '\u{AAF6}'
                            | '\u{ABED}'
                            | '\u{10A3F}'
                            | '\u{11046}'
                            | '\u{11070}'
                            | '\u{1107F}'
                            | '\u{110B9}'
                            | '\u{11133}'..='\u{11134}'
                            | '\u{111C0}'
                            | '\u{11235}'
                            | '\u{112EA}'
                            | '\u{1134D}'
                            | '\u{11442}'
                            | '\u{114C2}'
                            | '\u{115BF}'
                            | '\u{1163F}'
                            | '\u{116B6}'
                            | '\u{1172B}'
                            | '\u{11839}'
                            | '\u{1193D}'..='\u{1193E}'
                            | '\u{119E0}'
                            | '\u{11A34}'
                            | '\u{11A47}'
                            | '\u{11A99}'
                            | '\u{11C3F}'
                            | '\u{11D44}'..='\u{11D45}'
                            | '\u{11D97}'
                            | '\u{11F41}'..='\u{11F42}'
                    )
                }
                fn is_joining_script_letter(c: char) -> bool {
                    c.is_alphabetic()
                        && matches!(
                            c,
                            '\u{600}'..='\u{6FF}'
                                | '\u{700}'..='\u{74F}'
                                | '\u{750}'..='\u{77F}'
                                | '\u{8A0}'..='\u{8FF}'
                                | '\u{FB50}'..='\u{FDFF}'
                                | '\u{FE70}'..='\u{FEFF}'
                        )
                }
                let chars: Vec<char> = host.chars().collect();
                let is_separator =
                    |c: char| matches!(c, '.' | '\u{3002}' | '\u{FF0E}' | '\u{FF61}');
                let nfkc = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc();
                let uts46 = icu_normalizer::uts46::Uts46MapperBorrowed::new();
                chars.iter().enumerate().any(|(i, &c)| {
                    // Compatibility-mapped forms beyond the
                    // fullwidth range below: circled and
                    // parenthesised letters/digits, super- and
                    // subscripts, roman numerals, ligatures, the
                    // Kelvin sign, long s, halfwidth katakana and
                    // hangul, micro/ohm/angstrom signs, squared
                    // and CJK-compatibility forms, fractions,
                    // ordinal indicators, modifier letters and
                    // the like. UTS46 mapping is built on NFKC,
                    // and no char NFKC rewrites is kept verbatim
                    // by a browser: it either opens the mapped
                    // host (`exⓐample` opens `exaample`, halfwidth
                    // katakana opens the fullwidth label) or
                    // refuses the char outright (small forms,
                    // presentation forms). Judged per char, so a
                    // decomposed IDN spelling (base letter plus
                    // combining mark, each stable on its own) and
                    // case folding (an upper-case IDN label) stay
                    // accepted, as do the deviation spellings
                    // sharp s and final sigma, which NFKC leaves
                    // alone. The label separators are exempt:
                    // they separate labels rather than mapping
                    // onto a different host char.
                    if !c.is_ascii() && !is_separator(c) {
                        let mut buf = [0u8; 4];
                        if !nfkc.is_normalized(c.encode_utf8(&mut buf)) {
                            return true;
                        }
                        // Casefold-only UTS46 mappings NFKC
                        // leaves stable: Greek letters with
                        // ypogegrammeni expand to the vowel plus
                        // iota (ᾳ opens αι), the combining
                        // ypogegrammeni U+0345 becomes a full
                        // iota, and the Cyrillic small letters
                        // U+1C80..=U+1C88 map onto the ordinary
                        // letters (ᲀ opens в), so the saved
                        // spelling is not the host that opens.
                        // Pure case folding stays accepted: a
                        // mapping onto the char itself, its
                        // lower-case or its upper-case form (an
                        // upper-case IDN label, the small
                        // Cherokee letters IDNA maps onto their
                        // capitals) is the same host. An empty
                        // mapping is an ignored char and a
                        // U+FFFD mapping a disallowed one; both
                        // keep their existing handling below
                        // (the ignored/disallowed lists, and
                        // emoji labels a browser opens as shown).
                        let mapped: String =
                            uts46.map_normalize(std::iter::once(c)).collect();
                        if !mapped.is_empty()
                            && !mapped.contains('\u{FFFD}')
                            && !mapped.chars().eq(std::iter::once(c))
                            && !mapped.chars().eq(c.to_lowercase())
                            && !mapped.chars().eq(c.to_uppercase())
                        {
                            return true;
                        }
                    }
                    let prev = i
                        .checked_sub(1)
                        .map(|j| chars[j])
                        .filter(|&p| !is_separator(p));
                    let next = chars.get(i + 1).copied().filter(|&n| !is_separator(n));
                    match c {
                        '\u{200C}' => {
                            !(prev.is_some_and(is_virama)
                                && next.is_none_or(|n| n.is_alphabetic() && !n.is_ascii()))
                                && !(prev.is_some_and(is_joining_script_letter)
                                    && next.is_some_and(is_joining_script_letter))
                        }
                        '\u{200D}' => {
                            !(prev.is_some_and(is_virama)
                                && next.is_none_or(|n| n.is_alphabetic() && !n.is_ascii()))
                        }
                        '\u{AD}'
                        | '\u{34F}'
                        | '\u{61C}'
                        | '\u{115F}'..='\u{1160}'
                        | '\u{17B4}'..='\u{17B5}'
                        | '\u{180B}'..='\u{180F}'
                        | '\u{200B}'
                        | '\u{200E}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{3164}'
                        | '\u{E000}'..='\u{F8FF}'
                        | '\u{FDD0}'..='\u{FDEF}'
                        | '\u{FE00}'..='\u{FE0F}'
                        | '\u{FEFF}'
                        | '\u{FFA0}'
                        | '\u{FFF0}'..='\u{FFFF}'
                        | '\u{1BCA0}'..='\u{1BCA3}'
                        | '\u{1D173}'..='\u{1D17A}'
                        | '\u{E0000}'..='\u{E0FFF}'
                        | '\u{F0000}'..='\u{FFFFD}'
                        | '\u{100000}'..='\u{10FFFD}'
                        // Fullwidth ASCII variants (letters,
                        // digits, hyphen, underscore and the
                        // punctuation a browser otherwise
                        // allows): UTS46 maps each onto its
                        // ASCII counterpart, so the saved
                        // spelling is not the host that opens.
                        // U+FF0E is exempt: it is a label
                        // separator, like U+3002/U+FF61.
                        | '\u{FF01}'..='\u{FF0D}'
                        | '\u{FF0F}'..='\u{FF5E}' => true,
                        // Noncharacters at every plane end.
                        c if (c as u32) & 0xFFFE == 0xFFFE => true,
                        _ => false,
                    }
                })
            }
            // A label starting with a combining mark (general
            // category Mn/Mc/Me) has no base character for the
            // mark to combine with: IDNA refuses such a label
            // outright, so a browser rejects the whole address
            // (`https://\u{301}.example/` and the same mark
            // starting a later label, after any IDNA separator,
            // literal or percent-encoded). A mark after a base
            // in its label — a letter, digit, hyphen or
            // underscore, a Devanagari consonant before its
            // spacing vowel sign — is real IDN spelling and
            // stays accepted, so only the label-initial
            // position is judged. Judged on the decoded host,
            // like the checks above.
            fn label_starts_with_combining_mark(host: &str) -> bool {
                use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
                let categories =
                    icu_properties::CodePointMapData::<GeneralCategory>::new();
                host.split(['.', '\u{3002}', '\u{FF0E}', '\u{FF61}'])
                    .filter_map(|label| label.chars().next())
                    .any(|c| {
                        !c.is_ascii()
                            && GeneralCategoryGroup::Mark.contains(categories.get(c))
                    })
            }
            // An unassigned code point (general category Cn,
            // e.g. U+0378) is no character at all: IDNA has
            // nothing to map and a browser rejects the whole
            // address (`https://ex\u{378}ample.example/`,
            // literal or percent-encoded). Assigned symbols a
            // browser opens as shown (the snowman, the
            // copyright sign, emoji) are not Cn and stay.
            // The same goes for a label breaking the IDNA bidi
            // rule (UTS46 validity, judged by Bidi_Class): a
            // label carrying a right-to-left letter (R/AL) or
            // an Arabic-Indic digit (AN) must start with the
            // RTL letter — so a bare AN label, or AN/RTL after
            // a left-to-right letter, a European digit (EN),
            // an emoji or an underscore, rejects — and an RTL
            // label may carry only R/AL/AN/EN, separators,
            // terminators, neutrals and marks, must not mix
            // EN with AN in one label (the extended
            // Arabic-Indic digits are EN, so they mix with AN
            // but not with ASCII digits), and must end with
            // R/AL/EN/AN or a mark, not a neutral, terminator
            // or separator. A label with no R/AL/AN char is
            // unrestricted here (an accented letter before an
            // underscore, an emoji before a digit), and the
            // boundary-neutral joiners keep the context check
            // above. Judged per label on the decoded host,
            // like the checks above, so the two digit kinds in
            // different labels stay accepted.
            fn has_unassigned_or_bidi_invalid_label(host: &str) -> bool {
                use icu_properties::props::{BidiClass, GeneralCategory};
                let categories =
                    icu_properties::CodePointMapData::<GeneralCategory>::new();
                if host.chars().any(|c| {
                    !c.is_ascii() && categories.get(c) == GeneralCategory::Unassigned
                }) {
                    return true;
                }
                let bidi = icu_properties::CodePointMapData::<BidiClass>::new();
                host.split(['.', '\u{3002}', '\u{FF0E}', '\u{FF61}'])
                    .any(|label| {
                        let classes: Vec<BidiClass> =
                            label.chars().map(|c| bidi.get(c)).collect();
                        let Some(&first) = classes.first() else {
                            return false;
                        };
                        let is_rtl = |b: BidiClass| {
                            matches!(b, BidiClass::RightToLeft | BidiClass::ArabicLetter)
                        };
                        if !is_rtl(first) {
                            return classes
                                .iter()
                                .any(|&b| is_rtl(b) || b == BidiClass::ArabicNumber);
                        }
                        let has_en =
                            classes.contains(&BidiClass::EuropeanNumber);
                        let has_an = classes.contains(&BidiClass::ArabicNumber);
                        (has_en && has_an)
                            || classes.iter().any(|&b| {
                                !matches!(
                                    b,
                                    BidiClass::RightToLeft
                                        | BidiClass::ArabicLetter
                                        | BidiClass::ArabicNumber
                                        | BidiClass::EuropeanNumber
                                        | BidiClass::EuropeanSeparator
                                        | BidiClass::EuropeanTerminator
                                        | BidiClass::CommonSeparator
                                        | BidiClass::OtherNeutral
                                        | BidiClass::NonspacingMark
                                        | BidiClass::BoundaryNeutral
                                )
                            })
                            || !matches!(
                                classes.last().copied(),
                                Some(
                                    BidiClass::RightToLeft
                                        | BidiClass::ArabicLetter
                                        | BidiClass::ArabicNumber
                                        | BidiClass::EuropeanNumber
                                        | BidiClass::NonspacingMark
                                )
                            )
                    })
            }
            let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or(rest);
            if authority.is_empty() {
                return false;
            }
            // A blank-looking user name names nobody; a
            // blank-looking password under a real user name is
            // still a credential and stays accepted. Malformed
            // escapes in userinfo stay literal in a browser, so
            // they are judged as written.
            if let Some((userinfo, _)) = authority.rsplit_once('@') {
                let username = userinfo.split(':').next().unwrap_or(userinfo);
                let decoded = percent_decode(username).unwrap_or_else(|| username.into());
                if names_nothing(&decoded) {
                    return false;
                }
            }
            let host_port = authority.rsplit('@').next().unwrap_or(authority);
            // Whitespace names no host only in the host/port
            // part: inside the userinfo a browser percent-encodes
            // it (a user name or password carrying a literal
            // space opens as shown, like its `%20` spelling), so
            // refusing it there trapped a working address — the
            // blank-user-name check above still refuses a user
            // name that is only whitespace. A tab/newline never
            // reaches here: the caller refuses control characters
            // in the whole address, as playback does.
            if host_port.chars().any(char::is_whitespace) {
                return false;
            }
            let port_ok = |port: Option<&str>| match port {
                None | Some("") => true,
                Some(port) => {
                    port.bytes().all(|b| b.is_ascii_digit())
                        && port.parse::<u32>().is_ok_and(|port| port <= 65_535)
                }
            };
            if let Some(bracketed) = host_port.strip_prefix('[') {
                let Some((host, after)) = bracketed.split_once(']') else {
                    return false;
                };
                // WHATWG host parsing hands a bracketed host
                // straight to the IPv6 parser: no
                // percent-decoding, no zone identifier, no
                // IPvFuture. `Ipv6Addr`'s parser matches that
                // grammar, including the IPv4 tail's range and
                // leading-zero rules.
                if host.parse::<std::net::Ipv6Addr>().is_err() {
                    return false;
                }
                return match after {
                    "" => true,
                    _ => after
                        .strip_prefix(':')
                        .is_some_and(|port| port_ok(Some(port))),
                };
            }
            let (host, port) = match host_port.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (host_port, None),
            };
            // Judge the decoded host (see above): an encoded
            // space/control is the whitespace host already
            // refused literally, and an encoded label separator
            // splits labels like a literal dot. A label of only
            // blank-looking chars names no host; the IDNA label
            // separators count as dots here, as they do in a
            // browser. Empty labels (a trailing dot) keep their
            // existing acceptance.
            let Some(host) = percent_decode(host) else {
                return false;
            };
            let blank_label = host
                .split(['.', '\u{3002}', '\u{FF0E}', '\u{FF61}'])
                .any(|label| !label.is_empty() && window_caption_is_blank(label));
            !host.is_empty()
                && !blank_label
                && !has_forbidden_host_punctuation(&host)
                && !has_idna_mapped_or_disallowed_host_char(&host)
                && !label_starts_with_combining_mark(&host)
                && !has_unassigned_or_bidi_invalid_label(&host)
                && !host.chars().any(|c| c.is_whitespace() || c.is_control())
                && port_ok(port)
        }
        let web_address =
            rest.is_some_and(authority_names_a_host) && !url.chars().any(char::is_control);
        // The preserved-target arm still refuses what playback
        // itself refuses (a NUL, a control character inside a
        // URL-shaped target), and a blank stored target stays
        // rejected like a blank typed one. A stored target
        // containing " : " is representable: OPEN WEBSITE is a
        // raw last field whose loader re-joins the tail.
        let preserved_playback_target = field.preserved
            && !url.is_empty()
            && openrecorder_engine::open_url_control_char_error(&field.stored).is_none();
        if !web_address && !preserved_playback_target {
            return Err(DialogReject::MessageFocused {
                text: INVALID_URL_MESSAGE,
                focus: "url",
            });
        }
        if field.needs_representability_check() {
            reject_field_line_break(
                self.url.trim(),
                "This address contains a line break, which the macro file format cannot store — the address would change when the macro is saved and reloaded, opening a different address. Please remove the line break.",
                "url",
            )?;
        }
        // No separator check: see the preserved-target note
        // above — an address carrying " : " in its path/query
        // reloads exactly.
        cmd.apply_edit_dialog_fields(&EditDialogFields::Url(UrlDialogFields {
            url: field.stored,
        }));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// `btnTest_Click` "Test launch": C# only blank-checks the textbox
    /// and calls `Process.Start(txPath.Text)` — the draft is NOT applied
    /// to the command and no `http` validation runs, so edits made in
    /// the dialog never leak into the command on Test or Cancel. The
    /// launched text is the same quoted/padded-cleaned spelling Save
    /// would store, so Test opens what playback will open.
    pub fn test_launch(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &EditDialogHooks,
    ) -> Option<()> {
        // Resolve against the stored target like OK does, without
        // applying anything: an untouched stored spelling the field
        // cannot hold (a CR/LF comes back with the LF as a space)
        // is judged verbatim below instead of launching the
        // mangled form, and a line break this Test introduces is
        // refused like OK refuses it — `path_field_text` would
        // otherwise launch the LF-as-space / lone-CR-stripped
        // address, a different one than entered. The pasted-CRLF
        // artefact (`\r` plus the substituted space) still
        // collapses, matching what OK stores.
        let prev = lock_command(cmd).and_then(|guard| match guard.edit_dialog_fields() {
            Some(EditDialogFields::Url(f)) => Some(f.url),
            _ => None,
        });
        let (url, preserved) = match &prev {
            Some(prev) => {
                let field = preserved_path_field(prev, &self.url);
                let url = if field.preserved && field.stored.contains(['\r', '\n']) {
                    field.stored
                } else {
                    field.normalized
                };
                (url, field.preserved)
            }
            None => (path_field_text(&self.url), false),
        };
        if url.trim().is_empty() {
            return None;
        }
        if !preserved && text_has_line_break(self.url.trim()) {
            if let Some(notify) = &hooks.notify {
                notify(NotifyRequest::error(
                    "Could not open the address: it contains a line break, so it would open a different address than the one entered. Please remove the line break.",
                ));
            }
            return None;
        }
        // Still no scheme validation, but a target carrying control
        // characters would launch a different address than the one
        // shown (NUL truncation at the Windows shell, tab-stripping
        // in browsers) — refuse it like playback does.
        if let Some(e) = openrecorder_engine::open_url_control_char_error(&url) {
            if let Some(notify) = &hooks.notify {
                notify(NotifyRequest::error(format!(
                    "Could not open the address: {e}"
                )));
            }
            return None;
        }
        // `Process.Start(url)` throws when no handler/browser exists;
        // the unchecked `open_url` discarded that, so a failed Test
        // launch silently did nothing. Surface it like the other
        // dialog errors (the dialog itself stays open).
        if let Err(e) = host.open_url_checked(&url) {
            if let Some(notify) = &hooks.notify {
                notify(NotifyRequest::error(format!("Could not open {url}: {e}")));
            }
        }
        Some(())
    }

    pub fn from_form(form: &EditURLForm) -> Self {
        Self {
            url: form.get_url().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditURLForm) {
        form.set_url(self.url.as_str().into());
    }
}

// ===========================================================================
// open_edit_* — instantiate + wire + show lifecycle
// ===========================================================================
//
// Each returns `Ok(())` once the window is shown; completion is reported
// through `on_closed` exactly once. A command that isn't the matching
// editable type reports `Cancelled` immediately without showing.

/// Instantiate, populate and show `EditCommentForm`.
pub fn open_edit_comment(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| CommentDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditCommentForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = CommentDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditCommentForm_Load`: `ActiveControl = txCommentText`.
    form.invoke_focus_primary();
    Ok(())
}

// Instantiate, populate and show `EditCSharpForm` — the large

// ---- csFormPosition (registry `csFormPosition` = "W,H" outer size) ------

/// `EditCSharpForm_Load/FormClosed` persist the outer `Width,Height`
/// under `HKCU\Software\OpenMacroRecorder\csFormPosition`. The
/// port keeps the same "W,H" payload in the config dir for storage and
/// writes the same value back to HKCU on save (the registry is
/// Windows-only; off Windows the export is a no-op).
fn csharp_form_size_file() -> Option<std::path::PathBuf> {
    openrecorder_engine::config_dir().map(|d| d.join("csharp_form_size.txt"))
}

fn parse_csharp_form_size(text: &str) -> Option<(i32, i32)> {
    let (w, h) = text.trim().split_once(',')?;
    let (w, h): (i32, i32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    // A corrupt/hand-edited store must not collapse the editor to
    // 0px or ask for a gigantic surface: unusable dimensions parse
    // as absent (preferred size / registry fallback), the same
    // sanitize the main window geometry gets on load.
    if (1..=32_767).contains(&w) && (1..=32_767).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

fn load_csharp_form_size() -> Option<(i32, i32)> {
    // Same shadowing rule as the `settings_store` HKCU imports: a
    // missing OR corrupt file falls back to the one-time registry
    // import (C# reads `csFormPosition` from HKCU on every Load — the
    // file is only this implementation's persistence layer).
    if let Some(path) = csharp_form_size_file() {
        if let Ok(text) = openrecorder_engine::read_store_text(&path) {
            if let Some(size) = parse_csharp_form_size(&text) {
                return Some(size);
            }
        }
    }
    registry_csharp_form_size()
}

/// `Registry.CurrentUser.CreateSubKey("Software\\OpenMacroRecorder\\Macro
/// Recorder").GetValue("csFormPosition", ...)` — the specified store itself,
/// read as the fallback when the JSON-side file is absent/corrupt.
/// `None` off Windows or when the subkey/value is missing. The value
/// is a REG_SZ "W,H" (`SetValue` writes `Width + "," + Height`).
#[cfg(windows)]
fn registry_csharp_form_size() -> Option<(i32, i32)> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
    };
    const KEY_PATH: &str = "Software\\OpenMacroRecorder";
    const VALUE_NAME: &str = "csFormPosition";
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let sub_key = wide(KEY_PATH);
    let value_name = wide(VALUE_NAME);
    let mut hk: HKEY = std::ptr::null_mut();
    // SAFETY: standard registry calls; buffers are NUL-terminated UTF-16.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hk,
        )
    };
    if rc != 0 || hk.is_null() {
        return None;
    }
    let mut buf = [0u8; 64];
    let mut len = buf.len() as u32;
    let mut ty = 0u32;
    let rc = unsafe {
        RegQueryValueExW(
            hk,
            value_name.as_ptr(),
            std::ptr::null(),
            &mut ty,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    unsafe {
        RegCloseKey(hk);
    }
    if rc != 0 {
        return None;
    }
    // REG_SZ UTF-16LE, `len` includes the NUL terminator.
    let units = (len as usize / 2).min(buf.len() / 2);
    let words = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u16, units) };
    let text = String::from_utf16_lossy(words);
    parse_csharp_form_size(text.trim_end_matches('\0'))
}

#[cfg(not(windows))]
fn registry_csharp_form_size() -> Option<(i32, i32)> {
    None
}

/// Write the "W,H" payload to `path` via the shared tmp+rename helper —
/// a plain `fs::write` truncate could leave a torn file on crash (the
/// HKCU fallback masks it, but no store in this implementation writes non-atomically).
fn write_csharp_form_size_file(
    path: &std::path::Path,
    outer_w: i32,
    outer_h: i32,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        crate::config_dir::ensure_app_config_dir(dir)?;
    }
    openrecorder_engine::write_json_atomic(path, &format!("{outer_w},{outer_h}"))
}

fn save_csharp_form_size(outer_w: i32, outer_h: i32) {
    // `EditCSharpForm_FormClosed` writes `csFormPosition` to HKCU on
    // EVERY close — unconditional and independent of the file store,
    // so it runs even when there is no config dir (off Windows the
    // export is a no-op).
    openrecorder_engine::settings_store::export_windows_csharp_form_size(outer_w, outer_h);
    let Some(path) = csharp_form_size_file() else {
        return;
    };
    let _ = write_csharp_form_size_file(&path, outer_w, outer_h);
}

/// Outer (frame-inclusive) size of a Slint window — the value C#
/// `Control.Width/Height` reports.
fn window_outer_size(window: &slint::Window) -> (i32, i32) {
    let inner = window.size();
    let (ex, ey) = crate::strips::native_frame_extra(window);
    (
        inner.width as i32 + ex.round() as i32,
        inner.height as i32 + ey.round() as i32,
    )
}

fn restore_csharp_form_size<T: slint::ComponentHandle>(form: &T) {
    let Some((w, h)) = load_csharp_form_size() else {
        return;
    };
    let window = form.window();
    let (ex, ey) = crate::strips::native_frame_extra(window);
    window.set_size(slint::PhysicalSize::new(
        (w - ex.round() as i32).max(0) as u32,
        (h - ey.round() as i32).max(0) as u32,
    ));
}

fn persist_csharp_form_size<T: slint::ComponentHandle>(form: &T) {
    let (w, h) = window_outer_size(form.window());
    save_csharp_form_size(w, h);
}

/// sizable `Window` variant with its own `ok`/`cancel` callbacks.
pub fn open_edit_csharp(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| CSharpDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditCSharpForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    // `EditCSharpForm_Load`: restore the persisted outer size.
    restore_csharp_form_size(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = CSharpDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        persist_csharp_form_size(&f);
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    persist_csharp_form_size(&f);
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if session_finished(&session) {
                    return slint::CloseRequestResponse::HideWindow;
                }
                if let Some(f) = weak.upgrade() {
                    persist_csharp_form_size(&f);
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    {
        // Custom caption min/max (Sizable keeps all three buttons):
        // minimize -> winit minimize; maximize toggles zoom and feeds
        // `caption-maximized` for the restore glyph.
        let weak = form.as_weak();
        let session = session.clone();
        form.on_minimize(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    f.window().set_minimized(true);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_maximize_toggle(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    let maximized =
                        crate::strips::toggle_window_maximize(f.window(), f.get_window_maximized());
                    f.set_window_maximized(maximized);
                }
            })
        });
    }
    crate::dialog_shell::show_centered_resizable(&form)?;
    // `EditCSharpForm_Load`: `ActiveControl = txCSharpCode` — focus the
    // editor and select the whole text (BaseEditForm.ActiveControl
    // selects TextBox contents).
    form.invoke_select_all_code();
    Ok(())
}

/// Instantiate, populate and show `EditGotoForm`. `label_values` are
/// the sorted LABEL names — see [`label_values_for_dialog`].
pub fn open_edit_goto(
    cmd: SharedCommand,
    label_values: Vec<String>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| GotoDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditGotoForm::new()?;
    crate::bind_chrome_dark!(form);
    form.set_label_values(string_model(label_values.clone()));
    // ComboBox semantics: preselect the item matching the stored text.
    let mut draft = draft;
    draft.preselect(&label_values);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = GotoDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditGotoForm_Load`: `ActiveControl = cmbLabelName`.
    form.invoke_focus_primary();
    Ok(())
}

/// Wire `EditIfClipForm`'s Ctrl+Enter newline request: bare Enter
/// commits (`AcceptsReturn=false`), so the chord is the only
/// keyboard way to put a newline in the compared value.
pub(crate) fn wire_if_clip_ctrl_enter(form: &EditIfClipForm) {
    use slint::ComponentHandle as _;
    let weak = form.as_weak();
    form.on_insert_newline(move |anchor, cursor| {
        let Some(f) = weak.upgrade() else {
            return;
        };
        let (text, caret) = crate::dialogs_misc::insert_newline_at_selection(
            &f.get_clipboard_text(),
            anchor,
            cursor,
        );
        f.set_clipboard_text(text.into());
        f.invoke_set_clip_selection(caret, caret);
    });
}

/// Instantiate, populate and show `EditIfClipForm`. `host` supplies the
/// clipboard read for `btnTest`.
pub fn open_edit_if_clip(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| IfClipDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditIfClipForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    wire_if_clip_ctrl_enter(&form);
    let session = new_session(on_closed);
    let hooks = hooks_with_prevent_close(hooks, &session);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = IfClipDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => {
                        // Rejected OK is still a close attempt in C# —
                        // `OnClosing` consumed and reset the latch.
                        take_prevent_close(&session);
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let cmd = cmd.clone();
        let host = host.clone();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_test_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let draft = IfClipDraft::from_form(&f);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    draft.test(&cmd, &*host, &hooks, &f)
                }));
                match result {
                    Ok(r) => notify_if_result(&hooks, r),
                    Err(_) => notify_request_plain_error(&hooks),
                }
            })
        });
    }
    {
        let notify = hooks.notify.clone();
        let session = session.clone();
        form.on_help_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(n) = &notify {
                    n(NotifyRequest::titled(IF_HELP_MESSAGE, "IF statements tip"));
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_none() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                // `OnClosing` `e.Cancel = PreventFormClose` — an armed
                // latch keeps the window up for exactly one attempt.
                if finish_dialog(&weak, &session, DialogOutcome::Cancelled) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfClipForm_Load`: `ActiveControl = txClipboardText`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditIfCurIterForm`.
pub fn open_edit_if_cur_iter(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| IfCurIterDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditIfCurIterForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    let hooks = hooks_with_prevent_close(hooks, &session);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = IfCurIterDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => {
                        // Rejected OK is still a close attempt in C# —
                        // `OnClosing` consumed and reset the latch.
                        take_prevent_close(&session);
                        notify_reject(&hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_test_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let draft = IfCurIterDraft::from_form(&f);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    draft.test(&cmd, &hooks)
                }));
                match result {
                    Ok(r) => notify_if_result(&hooks, r),
                    Err(_) => notify_request_plain_error(&hooks),
                }
            })
        });
    }
    {
        let notify = hooks.notify.clone();
        let session = session.clone();
        form.on_help_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(n) = &notify {
                    n(NotifyRequest::titled(IF_HELP_MESSAGE, "IF statements tip"));
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_none() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                // `OnClosing` `e.Cancel = PreventFormClose` — an armed
                // latch keeps the window up for exactly one attempt.
                if finish_dialog(&weak, &session, DialogOutcome::Cancelled) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfCurIterForm_Load`: `ActiveControl = numericUpDown1`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditIfMessageForm`. `playback`
/// supplies the YES/NO prompt for `btnTest` (`ConfirmYesNo`).
pub fn open_edit_if_message(
    cmd: SharedCommand,
    playback: Arc<dyn PlaybackHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| IfMessageDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditIfMessageForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    let hooks = hooks_with_prevent_close(hooks, &session);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = IfMessageDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => {
                        // Rejected OK is still a close attempt in C# —
                        // `OnClosing` consumed and reset the latch.
                        take_prevent_close(&session);
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let cmd = cmd.clone();
        let playback = playback.clone();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_test_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let draft = IfMessageDraft::from_form(&f);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    draft.test(&cmd, &*playback, &hooks, &f)
                }));
                match result {
                    Ok(r) => notify_if_result(&hooks, r),
                    Err(_) => notify_request_plain_error(&hooks),
                }
            })
        });
    }
    {
        let notify = hooks.notify.clone();
        let session = session.clone();
        form.on_help_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(n) = &notify {
                    n(NotifyRequest::titled(IF_HELP_MESSAGE, "IF statements tip"));
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_none() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                // `OnClosing` `e.Cancel = PreventFormClose` — an armed
                // latch keeps the window up for exactly one attempt.
                if finish_dialog(&weak, &session, DialogOutcome::Cancelled) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfMessageForm_Load`: `ActiveControl = txMessage`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditLabelForm`.
pub fn open_edit_label(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| LabelDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditLabelForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = LabelDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditLabelForm_Load`: `ActiveControl = txLabelName`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditMessageBoxForm`.
pub fn open_edit_message_box(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| MessageBoxDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditMessageBoxForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = MessageBoxDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditMessageBoxForm_Load`: `ActiveControl = txMessage`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditPlayMacroForm`. `browse` is the
/// shell's `.mcr` file picker, called with the field text, the
/// stored value it was loaded from, and the field text as first
/// displayed (the seed must come from the stored spelling while
/// the field is untouched — the single-line field mangles a
/// stored CR/LF directory component — and from the typed
/// spelling once the text is edited away from that display) —
/// return the picked path (the specified `OpenFileDialog` filter is
/// `Macro files (*.mcr)|*.mcr|All files (*.*)|*.*`) or `None` on
/// cancel; the path is written into the form like
/// `txPath.Text = dialog.FileName`.
pub fn open_edit_play_macro(
    cmd: SharedCommand,
    browse: Option<Rc<dyn Fn(&str, &str, &str) -> Option<String>>>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| PlayMacroDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditPlayMacroForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = PlayMacroDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let browse = browse.clone();
        let session = session.clone();
        let stored = draft.path.clone();
        let initial_display = form.get_path().to_string();
        form.on_browse(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let (Some(f), Some(b)) = (weak.upgrade(), &browse) else {
                    return;
                };
                if let Some(path) = b(&f.get_path(), &stored, &initial_display) {
                    f.set_path(path.as_str().into());
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditPlayMacroForm_Load`: `ActiveControl = txPath`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditRasForm`. `ras_values` are the
/// connection entries — see [`RasDraft::load`] for the specified source.
pub fn open_edit_ras(
    cmd: SharedCommand,
    ras_values: Vec<String>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| RasDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditRasForm::new()?;
    crate::bind_chrome_dark!(form);
    let values = sorted_combo_values(ras_values);
    form.set_ras_values(string_model(values.clone()));
    // ComboBox semantics: preselect the item matching the stored text.
    let mut draft = draft;
    draft.preselect(&values);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = RasDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject(&hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditRasForm_Load`: `ActiveControl = lstRASConnections`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditRepeatForm`.
pub fn open_edit_repeat(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| RepeatDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditRepeatForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = RepeatDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditRepeatForm_Load`: `ActiveControl = txtRepeatCount`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditShutdownForm`.
pub fn open_edit_shutdown(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| ShutdownDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditShutdownForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = ShutdownDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject(&hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // BaseEditForm leaves `ActiveControl` on btnOk.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditURLForm`. `host` performs the
/// `open_url` call for `btnTest` "Test launch".
pub fn open_edit_url(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match lock_command(&cmd).and_then(|c| UrlDraft::load(&*c)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditURLForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let cmd = cmd.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let draft = UrlDraft::from_form(&f);
                match draft.commit(&cmd) {
                    Ok(()) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed);
                    }
                    Err(reject) => notify_reject_focus(&f, &hooks, &reject),
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let cmd = cmd.clone();
        let host = host.clone();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_test_launch(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let draft = UrlDraft::from_form(&f);
                draft.test_launch(&cmd, &*host, &hooks);
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // BaseEditForm leaves `ActiveControl` on btnOk.
    form.invoke_focus_primary();
    Ok(())
}

// ===========================================================================
// Tests — every draft's field mapping against the real command structs
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Headless `FocusField` for draft-level tests (no Slint form).
    struct NoFocus;
    impl FocusField for NoFocus {
        fn focus_field(&self, _key: &str) {}
    }
    use openrecorder_engine::backends::MockHost;
    use openrecorder_engine::commands::flow::{
        CommentCommand, GotoCommand, LabelCommand, PlayMacroCommand,
    };
    use openrecorder_engine::commands::misc::{
        MessageBoxCommand, RasCommand, RunCSharpCommand, ShutdownCommand, UrlCommand,
    };
    use openrecorder_engine::commands_wait::RepeatCommand;
    use openrecorder_engine::mcr;
    use std::sync::{Arc, Mutex};

    fn shared<C: MacroCommand + 'static>(cmd: C) -> SharedCommand {
        Arc::new(Mutex::new(cmd))
    }

    #[test]
    fn raw_fields_reject_field_separator() {
        // Raw `.mcr` fields store " :: " literally. RASCONNECT
        // and OPEN WEBSITE are raw last fields whose loader
        // re-joins the tail, so an interior " : " (a connection
        // named "VPN : Office", a query carrying " : ") is exact
        // there and must be accepted. Re-joined last fields
        // (GOTO, PLAY MACRO), the LABEL
        // prefix field and the anchored REPEAT prompt carry it
        // exactly and must accept it; literal " :: " stays
        // accepted everywhere raw.
        let cmd = shared(GotoCommand {
            label_name: "orig".into(),
        });
        let draft = GotoDraft {
            label_name: "a : b".into(),
            label_index: -1,
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "GOTO : a : b");
        let back = mcr::parse_commands("GOTO : a : b\n").unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), "GOTO : a : b");

        let cmd = shared(LabelCommand {
            label_name: "orig".into(),
        });
        let draft = LabelDraft {
            label_name: "a : b".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "LABEL : a : b");

        // COMMENT is a prefix field too: every spelling is exact
        // (the draft trims the ends, interior untouched).
        let cmd = shared(CommentCommand {
            text: "orig".into(),
        });
        for text in ["a : b", "a :: b", "x{#crlf#}y", "note :"] {
            CommentDraft { text: text.into() }.commit(&cmd).unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            assert_eq!(line, format!("COMMENT : {text}"));
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }

        let cmd = shared(PlayMacroCommand {
            filename: "orig.mcr".into(),
        });
        let draft = PlayMacroDraft {
            path: "a : b.mcr".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "PLAY MACRO : a : b.mcr"
        );
        let draft = PlayMacroDraft {
            path: "a :: b.mcr".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "PLAY MACRO : a :: b.mcr"
        );

        let cmd = shared(RasCommand {
            connection_name: "orig".into(),
        });
        let draft = RasDraft {
            connection_name: "VPN : Office".into(),
            connection_index: -1,
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "RASCONNECT : VPN : Office");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(UrlCommand {
            url: "https://example.com".into(),
        });
        let draft = UrlDraft {
            url: "https://example.com/?q=a : b".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "OPEN WEBSITE : https://example.com/?q=a : b");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        // REPEAT prompt text is a raw middle field whose loader
        // anchors the random flag/upper limit to the last two
        // fields and re-joins the prompt: an interior separator
        // round-trips, and a trailing " :" merges with the
        // following separator but the loader returns the colon
        // to the prompt, so it is exact too.
        let cmd = shared(RepeatCommand::new());
        let draft = RepeatDraft {
            repeat_mode: 1,
            prompt_text: "How many : times?".into(),
            ..Default::default()
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        let draft = RepeatDraft {
            prompt_text: "How many :".into(),
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        // A prompt tail mimicking the canonical random flag/upper
        // pair is refused in every mode: written raw, the loader
        // resolves it positionally, cutting the prompt at the
        // separator and flipping the mode ("How many : 1" in
        // prompt mode reloaded as random with upper 0; "x : 0" in
        // random mode reloaded as fixed). The command is left
        // untouched by each refused commit.
        for (mode, prompt) in [
            (1, "How many : 1"),
            (1, "How many : 0"),
            (1, "x : 1 : 5"),
            (1, "x : 0 : -3"),
            (3, "x : 0"),
            (0, "x : 1 : 99999999999999999999"),
            // A trailing colon does not rescue a tail mimic: the
            // positional flag/upper pair still claims the line.
            (1, "x : 1 : 5 :"),
        ] {
            let cmd = shared(RepeatCommand::new());
            let before = lock_command(&cmd).unwrap().to_line();
            let draft = RepeatDraft {
                repeat_mode: mode,
                repeat_count: 3,
                repeat_count_text: "3".into(),
                prompt_text: prompt.into(),
                random_upper_limit: 9,
                random_upper_limit_text: "9".into(),
            };
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "mode {mode} prompt {prompt:?} must be refused"
            );
            assert_eq!(lock_command(&cmd).unwrap().to_line(), before);
        }
        // Near-miss spellings the loader's re-join does carry
        // exactly stay accepted and round-trip byte-identically:
        // a non-flag segment, a flag segment followed by a
        // non-integer, and a flag segment only after a later
        // separator.
        for prompt in [
            "x : 2",
            "x : 1 : y",
            "x : 0 : y",
            "x : y : 1 : 5",
            ":",
            "foo :",
            "x : 1 :",
            "a : b :",
        ] {
            let cmd = shared(RepeatCommand::new());
            let draft = RepeatDraft {
                repeat_mode: 1,
                prompt_text: prompt.into(),
                ..Default::default()
            };
            draft.commit(&cmd).unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(
                lock_command(&back[0]).unwrap().to_line(),
                line,
                "prompt {prompt:?}"
            );
        }

        // RUN CSHARP code is raw apart from {#crlf#}, but it is
        // the only field and the loader re-joins the tail, so a
        // ternary with spaced colon round-trips and is accepted;
        // a trailing " :" is carried by the writer's sacrificial
        // suffix.
        let cmd = shared(RunCSharpCommand {
            csharp_code: "class Program { static void Main() {} }".into(),
        });
        let draft = CSharpDraft {
            code: "class Program { static void Main() { var x = true ? 1 : 2; } } // note :".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert!(line.ends_with("// note : :"), "{line}");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        // A literal "{#crlf#}" in the source would read back as a
        // line break, since that spelling stores the code's own
        // line breaks.
        let draft = CSharpDraft {
            code: "class Program { static void Main() { var s = \"{#crlf#}\"; } }".into(),
        };
        assert!(matches!(draft.commit(&cmd), Err(DialogReject::Message(_))));
    }

    #[test]
    fn raw_trailing_fields_accept_lone_colon() {
        // A raw LAST field of exactly ":" used to vanish on
        // save/reload (the loader strips one trailing " :" before
        // splitting, leaving e.g. `GOTO :`, which matches no
        // command) and the dialogs refused it — LABEL included,
        // since no GOTO could reference such a label. The writer
        // now appends a sacrificial " :" for the strip to consume
        // and GOTO re-joins its tail, so ":" round-trips in every
        // raw last field and the LABEL/GOTO pair stays matchable.
        // A lone ":" in a MIDDLE field (REPEAT prompt text)
        // always round-tripped and stays accepted.
        let cmd = shared(GotoCommand {
            label_name: "orig".into(),
        });
        let draft = GotoDraft {
            label_name: ":".into(),
            label_index: -1,
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "GOTO : : :");
        let back = mcr::parse_commands("GOTO : : :\n").unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), "GOTO : : :");

        let cmd = shared(LabelCommand {
            label_name: "orig".into(),
        });
        LabelDraft {
            label_name: ":".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "LABEL : :");

        let cmd = shared(PlayMacroCommand {
            filename: "orig.mcr".into(),
        });
        PlayMacroDraft { path: ":".into() }.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "PLAY MACRO : : :"
        );

        let cmd = shared(RasCommand {
            connection_name: "orig".into(),
        });
        RasDraft {
            connection_name: ":".into(),
            connection_index: -1,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "RASCONNECT : : :");

        // OPEN WEBSITE trailing " :" (a lone ":" fails the http
        // check, not the separator one).
        let cmd = shared(UrlCommand {
            url: "https://example.com".into(),
        });
        UrlDraft {
            url: "https://example.com/?q=x :".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "OPEN WEBSITE : https://example.com/?q=x : :"
        );

        // REPEAT prompt text is a raw middle field: ":" re-splits
        // back to itself, flags intact.
        let cmd = shared(RepeatCommand::new());
        let draft = RepeatDraft {
            repeat_mode: 1,
            prompt_text: ":".into(),
            ..Default::default()
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
    }

    #[test]
    fn trailing_nul_last_fields_follow_round_trip_and_use() {
        // The writer shields a trailing NUL in a raw last field
        // behind a sacrificial " :" suffix, so it reloads exactly.
        // RUN CSHARP therefore accepts it (trim-exposed spelling
        // included). The other batch-4 fields still refuse it,
        // each for its own reason: LABEL is a prefix payload with
        // no shield, so a trailing NUL is still stripped as
        // line-boundary padding on reload; a GOTO target ending
        // in a NUL could never match such a LABEL; PLAY MACRO /
        // RASCONNECT / OPEN WEBSITE refuse a NUL anywhere because
        // no file, connection or address can carry one. COMMENT
        // already drops NULs (pinned in its own test).
        let cmd = shared(GotoCommand {
            label_name: "orig".into(),
        });
        for bad in ["abc\0", "\0"] {
            assert!(
                matches!(
                    GotoDraft {
                        label_name: bad.into(),
                        label_index: -1,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "GOTO {bad:?} must be rejected"
            );
        }
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "GOTO : orig");
        // Verbatim store: "abc\0 " ends in a space, not at the
        // stripped boundary, and round-trips like an interior NUL.
        for ok in ["a\0b", "abc\0 "] {
            GotoDraft {
                label_name: ok.into(),
                label_index: -1,
            }
            .commit(&cmd)
            .unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }

        let cmd = shared(LabelCommand {
            label_name: "orig".into(),
        });
        for bad in ["abc\0", "abc\0 ", "\0"] {
            assert!(
                matches!(
                    LabelDraft {
                        label_name: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "LABEL {bad:?} must be rejected"
            );
        }
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "LABEL : orig");
        LabelDraft {
            label_name: "a\0b".into(),
        }
        .commit(&cmd)
        .unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(PlayMacroCommand {
            filename: "orig.mcr".into(),
        });
        for bad in ["a.mcr\0", "a.mcr\0 ", "\0"] {
            assert!(
                matches!(
                    PlayMacroDraft { path: bad.into() }.commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "PLAY MACRO {bad:?} must be rejected"
            );
        }
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "PLAY MACRO : orig.mcr"
        );
        // Unlike GOTO/LABEL above, an interior NUL is refused
        // too: it round-trips, but no file can carry one in its
        // name, so the child would never play (pinned in
        // `play_macro_rejects_nul_anywhere_in_path`).
        assert!(matches!(
            PlayMacroDraft {
                path: "a\0b.mcr".into(),
            }
            .commit(&cmd),
            Err(DialogReject::Message(_))
        ));

        let cmd = shared(RasCommand {
            connection_name: "orig".into(),
        });
        // A NUL anywhere in the connection name refuses, interior
        // included: it round-trips in the file, but no connection
        // can carry one and playback errors on it.
        for bad in ["VPN\0", "\0", "V\0PN", "VPN\0 "] {
            assert!(
                matches!(
                    RasDraft {
                        connection_name: bad.into(),
                        connection_index: -1,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "RASCONNECT {bad:?} must be rejected"
            );
        }
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "RASCONNECT : orig");
        // A stored NUL name refuses on an untouched OK too, even
        // combined with a spelling the field cannot hold.
        let cmd = shared(RasCommand {
            connection_name: "V\0PN\r\n".into(),
        });
        let draft = RasDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert!(matches!(draft.commit(&cmd), Err(DialogReject::Message(_))));

        let cmd = shared(UrlCommand {
            url: "https://example.com".into(),
        });
        assert!(UrlDraft {
            url: "https://example.com/\0".into(),
        }
        .commit(&cmd)
        .is_err());
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "OPEN WEBSITE : https://example.com"
        );

        let cmd = shared(RunCSharpCommand {
            csharp_code: "class Program { static void Main() {} }".into(),
        });
        // Trim-exposed spelling included: the shielded writer
        // carries the trailing NUL through save/reload exactly.
        for entered in [
            "class Program { static void Main() {} }\0",
            "class Program { static void Main() {} }\0 ",
        ] {
            CSharpDraft {
                code: entered.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("RUN CSHARP {entered:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::RunCSharp(ref f)
                    if f.csharp_code == "class Program { static void Main() {} }\0"
            ));
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }
        CSharpDraft {
            code: "class Program { static void Main() { var s = \"a\0b\"; } }".into(),
        }
        .commit(&cmd)
        .unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
    }

    #[test]
    fn csharp_form_size_rejects_unusable_dimensions() {
        // A hand-edited/corrupt csFormPosition went straight into
        // set_size: "0,0"/negatives collapse the editor, huge values
        // ask for a gigantic surface. Unusable sizes must parse as
        // absent so the dialog opens at its preferred size.
        assert_eq!(parse_csharp_form_size("900,700"), Some((900, 700)));
        assert_eq!(parse_csharp_form_size("0,0"), None);
        assert_eq!(parse_csharp_form_size("-5,700"), None);
        assert_eq!(parse_csharp_form_size("900,-1"), None);
        assert_eq!(parse_csharp_form_size("2147483647,700"), None);
        assert_eq!(parse_csharp_form_size("900,100000"), None);
        assert_eq!(parse_csharp_form_size("garbage"), None);
    }

    fn fields(cmd: &SharedCommand) -> EditDialogFields {
        lock_command(cmd).unwrap().edit_dialog_fields().unwrap()
    }

    // -- COMMENT ---------------------------------------------------------

    #[test]
    fn comment_load_apply_trims_and_rejects_blank() {
        let cmd = shared(CommentCommand {
            text: "hello".into(),
        });
        let d = CommentDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.text, "hello");

        let mut d = d;
        d.text = "  note  ".into();
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Comment(ref f) if f.text == "note"
        ));
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "COMMENT : note");

        d.text = "   ".into();
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_COMMENT_MESSAGE,
                focus: "comment",
            })
        );
    }

    #[test]
    fn comment_pasted_crlf_survives_save_reload() {
        // Pasting CRLF text into the single-line comment editor: Slint
        // turns `\n` into a space but keeps the `\r`. The stored text
        // must not carry a raw `\r` — the `.mcr` loader splits lines on
        // a lone `\r` too (`csharp_lines`), so the comment would be
        // silently truncated at the `\r` on the next load.
        let cmd = shared(CommentCommand { text: "old".into() });
        let d = CommentDraft {
            text: "first\r second".into(),
        };
        d.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert!(!line.contains('\r'), "raw CR in saved line: {line:?}");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(
            lock_command(&back[0]).unwrap().to_line(),
            "COMMENT : first second"
        );
    }

    #[test]
    fn comment_pasted_cr_only_and_nul_survive_save_reload() {
        // CR-only line breaks reach the draft as a lone `\r` with no
        // substituted space after it: dropping it joined the words
        // (`firstsecond`). It is a line break, so it stores as the
        // one space the editor shows, exactly like LF/CRLF.
        let cmd = shared(CommentCommand { text: "old".into() });
        for (pasted, stored) in [
            ("first\rsecond", "first second"),
            ("first\r\nsecond", "first second"),
            ("first\nsecond", "first second"),
            // A trailing NUL is line-boundary padding to the loader
            // and an interior one truncates copies/descriptions, so
            // neither is stored — the in-memory text now matches
            // what a save/reload round-trip would produce.
            ("note\0\0", "note"),
            ("a\0b", "ab"),
        ] {
            CommentDraft {
                text: pasted.into(),
            }
            .commit(&cmd)
            .unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            assert_eq!(line, format!("COMMENT : {stored}"), "pasted {pasted:?}");
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(back.len(), 1);
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }

        // A comment of only NULs used to be accepted (`Trim` keeps
        // them) and then reload as the empty comment the dialog
        // rejects; it is blank, and the command stays untouched.
        assert_eq!(
            CommentDraft {
                text: "\0\0".into(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_COMMENT_MESSAGE,
                focus: "comment",
            })
        );
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "COMMENT : ab");
    }

    // -- RUN CSHARP --------------------------------------------------------

    #[test]
    fn csharp_load_apply_validates_program_and_main() {
        let code = "public class Program\r\n{\r\n\tpublic static void Main()\r\n\t{\r\n\t}\r\n}";
        let cmd = shared(RunCSharpCommand {
            csharp_code: code.into(),
        });
        let d = CSharpDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.code, code);

        let mut d = d;
        d.code = format!("  {code}  ");
        d.commit(&cmd).unwrap();
        // Trimmed on store; to_line keeps the {#crlf#} escaping 1:1.
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::RunCSharp(ref f) if f.csharp_code == code
        ));

        // The standard args-taking entry point (and spaced parens)
        // is valid C# the runner executes fine; the dialog must not
        // reject it for lacking the literal substring "Main()".
        for good in [
            "class Program { static void Main(string[] args) {} }",
            "class Program { static void Main () {} }",
            // Comments are trivia between the name and the paren,
            // exactly like the whitespace above: valid C# the
            // runner executes fine.
            "class Program { static void Main /* entry */ () {} }",
            "class Program { static void Main // entry\n () {} }",
            // Comment/string text before the real entry point must
            // not confuse the scan either way.
            "class Program { static string S = \"Main() \\\" }\"; static void Main() {} }",
            "class Program { /* \" Main() */ static void Main() {} }",
            "class Program { static string S = @\"Main() \"\" }\"; static void Main() {} }",
            "class Program { static string S = \"\"\"Main() \" }\"\"\"; static void Main() {} }",
            "class Program { static string S = $\"{\"Main()\"}\"; static void Main() {} }",
            // Other entry-point signatures the runner executes:
            // async Task<int>, expression-bodied int, verbatim
            // name, attributes, qualified parameter type, and a
            // suitable overload beside an instance Main.
            "class Program { public static async System.Threading.Tasks.Task<int> Main(string[] args) {} }",
            "class Program { static int Main() => 0; }",
            "class Program { static void @Main() {} }",
            "class Program { [System.STAThread] static void Main(System.String[] args) {} }",
            "class Program { void Main() {} static void Main(string[] args) {} }",
            "struct Program { static void Main() {} }",
        ] {
            let d = CSharpDraft { code: good.into() };
            let mut guard = lock_command(&cmd).unwrap();
            assert!(d.apply(&mut *guard).is_ok(), "code {good:?} rejected");
        }

        for bad in [
            "",
            "   ",
            "class Foo {}",
            "class Program {}",
            // A paren inside the comment is not the entry point's.
            "class Program { static void Main /* () */ }",
            "class Program { static void Main // ()\n }",
            // `Main(` that exists only in a comment or a literal
            // is not an entry point: accepting it saved code the
            // runner then failed to compile at playback.
            "class Program { /* static void Main() {} */ }",
            "class Program { // static void Main() {}\n }",
            "class Program { static string S = \"static void Main() {}\"; }",
            "class Program { static string S = @\"static void Main() {}\"; }",
            "class Program { static string S = \"\"\"static void Main() {}\"\"\"; }",
            "class Program { static string S = $\"{\"Main()\"}\"; }",
            // A call to a Main that is never defined is not an
            // entry point either.
            "class Program { static void Foo() { Main(); } }",
            "class Program { static void Foo() { Program.Main(); } }",
            // `éMain` is one identifier, not `Main`.
            "class Program { static void éMain() {} }",
            // `Program` that exists only in a comment or literal
            // (or as part of a longer identifier) is not the
            // Program class the template requires.
            "// Program\nclass Foo { static void Main() {} }",
            "class Foo { static string S = \"Program\"; static void Main() {} }",
            "class Foo { static string S = @\"Program\"; static void Main() {} }",
            "class Program2 { static void Main() {} }",
            "class MyProgram { static void Main() {} }",
            // A Main definition that is not a suitable entry
            // point — instance, wrong return type, async void,
            // wrong parameters, or a delegate type — saved fine
            // and only failed when the runner compiled it.
            "class Program { void Main() {} }",
            "class Program { public void Main(string[] args) {} }",
            "class Foo { void Main() {} } // Program",
            "class Program { static string Main() => \"\"; }",
            "class Program { static bool Main() {} }",
            "class Program { static string[] Main() {} }",
            "class Program { static System.Collections.Generic.List<int> Main() {} }",
            "class Program { static System.Threading.Tasks.Task<string> Main() {} }",
            "class Program { static async void Main() {} }",
            "class Program { static void Main(int x) {} }",
            "class Program { static void Main(string args) {} }",
            "class Program { static void Main(string[] args, int x) {} }",
            "class Program { static void Main(object[] args) {} }",
            "class Program { static void Main(ref string[] args) {} }",
            "class Program { delegate void Main(); }",
        ] {
            let d = CSharpDraft { code: bad.into() };
            let mut guard = lock_command(&cmd).unwrap();
            assert_eq!(
                d.apply(&mut *guard),
                Err(DialogReject::MessageFocused {
                    text: INVALID_CSHARP_MESSAGE,
                    focus: "code",
                }),
                "code {bad:?} should be rejected"
            );
        }
    }

    // -- csFormPosition store --------------------------------------------

    /// Unique scratch dir per test (no tempfile dev-dep in this crate).
    fn csharp_size_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "csharp-form-size-{tag}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn csharp_form_size_parse_trims_and_rejects() {
        // `int.Parse(Substring)` needs exact `int,int`; this implementation trims
        // whitespace (documented tolerant divergence, audit §6.3).
        assert_eq!(parse_csharp_form_size("800,600"), Some((800, 600)));
        assert_eq!(parse_csharp_form_size(" 800 , 600 "), Some((800, 600)));
        assert_eq!(parse_csharp_form_size("800"), None);
        assert_eq!(parse_csharp_form_size("a,b"), None);
        assert_eq!(parse_csharp_form_size("800,600,1"), None);
        assert_eq!(parse_csharp_form_size(""), None);
        // Negative dims parse like `int.Parse` would, but are
        // rejected as unusable (settings/geometry audit 2026-12-14):
        // restoring them collapsed the editor to 0px instead of
        // opening at the preferred size.
        assert_eq!(parse_csharp_form_size("-1,-1"), None);
    }

    #[test]
    fn csharp_form_size_write_roundtrips_and_rewrites() {
        let dir = csharp_size_test_dir("roundtrip");
        let path = dir.join("csharp_form_size.txt");
        write_csharp_form_size_file(&path, 800, 600).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "800,600");
        assert_eq!(
            parse_csharp_form_size(&std::fs::read_to_string(&path).unwrap()),
            Some((800, 600))
        );
        // Repeat write (OK then Cancel close paths) lands the latest
        // payload — the unique tmp sibling never collides.
        write_csharp_form_size_file(&path, 1024, 768).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1024,768");
        // No `.tmp*` litter left in the store dir.
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csharp_form_size_write_failure_leaves_no_partial_file() {
        // Parent component is a REGULAR FILE, so `create_dir_all` fails
        // before any tmp file is created — the destination must not
        // exist and no tmp sibling may be left behind.
        let dir = csharp_size_test_dir("failure");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let bad = blocker.join("csharp_form_size.txt");
        assert!(write_csharp_form_size_file(&bad, 800, 600).is_err());
        assert!(!bad.exists());
        // The blocker "directory" is untouched.
        assert_eq!(std::fs::read(&blocker).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- GOTO --------------------------------------------------------------

    #[test]
    fn goto_stores_verbatim_and_rejects_blank() {
        let cmd = shared(GotoCommand {
            label_name: "start".into(),
        });
        let d = GotoDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.label_name, "start");

        let mut d = d;
        d.label_name = "  padded  ".into(); // verbatim, no trim on store
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Goto(ref f) if f.label_name == "  padded  "
        ));

        d.label_name = "  ".into();
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_LABEL_MESSAGE,
                focus: "label",
            })
        );
    }

    #[test]
    fn goto_label_values_sorted_with_duplicates() {
        let mut collection = MacroCommandsCollection::new();
        for name in ["zebra", "Apple", "mango", "Apple"] {
            collection.add(mcr::shared_command(LabelCommand {
                label_name: name.into(),
            }));
        }
        let values = label_values_for_dialog(&collection);
        // `FindAllLabels` adds one combo item PER LabelCommand row —
        // duplicates survive (ComboBox.Sorted orders, never dedupes).
        assert_eq!(values, vec!["Apple", "Apple", "mango", "zebra"]);
    }

    #[test]
    fn goto_preselect_matches_label_case_exactly() {
        // LABEL lookup at playback is case-sensitive, so "Top" and
        // "top" are distinct targets. The combo syncs its text from
        // the preselected index (`changed current-index`), so a
        // case-insensitive preselect would silently rewrite the
        // stored GOTO target on a no-op OK.
        let values = vec!["Top".to_string(), "top".to_string()];
        let mut d = GotoDraft {
            label_name: "top".into(),
            label_index: -1,
        };
        d.preselect(&values);
        assert_eq!(d.label_index, 1);

        let mut d = GotoDraft {
            label_name: "Top".into(),
            label_index: -1,
        };
        d.preselect(&values);
        assert_eq!(d.label_index, 0);

        // No exact LABEL: nothing preselected, stored text preserved.
        let mut d = GotoDraft {
            label_name: "TOP".into(),
            label_index: -1,
        };
        d.preselect(&values);
        assert_eq!(d.label_index, -1);
        assert_eq!(d.label_name, "TOP");
    }

    // -- IF CLIPBOARD ------------------------------------------------------

    #[test]
    fn if_clip_modes_map_flags_and_compare_type() {
        let cmd = shared(IfClipboardCommand {
            compared_text: "x".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        let d = IfClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.compare_mode, 0);
        assert_eq!(d.clipboard_text, "x");

        for (mode, ct, contains) in [
            (0, ClipboardCompareType::Equals, false),
            (1, ClipboardCompareType::Contains, true),
            (2, ClipboardCompareType::GreaterThan, false),
            (3, ClipboardCompareType::Empty, false),
        ] {
            let d = IfClipDraft {
                // GreaterThan needs a numeric compared text.
                clipboard_text: if mode == 2 { "5".into() } else { "v".into() },
                not_equal: true,
                compare_mode: mode,
            };
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfClip(ref f)
                    if f.compare_type == ct && f.contains == contains && f.not_equals
            ));
        }
        // EMPTY mode allows blank text; other modes reject it.
        let mut d = IfClipDraft {
            clipboard_text: String::new(),
            compare_mode: 3,
            ..Default::default()
        };
        d.commit(&cmd).unwrap();
        d.compare_mode = 0;
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_IF_CLIP_TEXT_MESSAGE,
                focus: "clip",
            })
        );
    }

    #[test]
    fn if_clip_stored_empty_text_survives_untouched_ok() {
        // A stored empty compared text outside EMPTY mode is a real
        // condition the loader accepts and playback honours: Contains
        // "" is true exactly when the clipboard holds text, and the
        // NOT flag inverts either spelling. The blank-text gate used
        // to reject it on an untouched OK — and on an OK that only
        // toggled NOT — trapping the dialog until the text or mode
        // was changed into a different condition.
        for (compare_type, contains, not_equals) in [
            (ClipboardCompareType::Contains, true, false),
            (ClipboardCompareType::Equals, false, true),
        ] {
            let cmd = shared(IfClipboardCommand {
                compared_text: String::new(),
                contains,
                not_equals,
                compare_type,
            });
            let d = IfClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfClip(ref f)
                    if f.compared_text.is_empty()
                        && f.compare_type == compare_type
                        && f.contains == contains
                        && f.not_equals == not_equals
            ));
            // Toggling only the sibling NOT flag saves too.
            let d = IfClipDraft {
                not_equal: !not_equals,
                ..d
            };
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfClip(ref f)
                    if f.compared_text.is_empty() && f.not_equals == !not_equals
            ));
        }
        // Fresh blank text still rejects, and so does switching the
        // mode of a stored empty text to another non-EMPTY mode
        // while leaving it blank — only the stored combination is
        // exempt.
        let cmd = shared(IfClipboardCommand {
            compared_text: "x".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        assert!(matches!(
            IfClipDraft {
                clipboard_text: String::new(),
                compare_mode: 1,
                ..Default::default()
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused { focus: "clip", .. })
        ));
        let cmd = shared(IfClipboardCommand {
            compared_text: String::new(),
            contains: true,
            not_equals: false,
            compare_type: ClipboardCompareType::Contains,
        });
        assert!(matches!(
            IfClipDraft {
                clipboard_text: String::new(),
                compare_mode: 0,
                ..Default::default()
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused { focus: "clip", .. })
        ));
    }

    #[test]
    fn if_clip_trailing_colon_loaded_text_survives_untouched_ok() {
        // Compared text ending in " :" loads from the sacrificial
        // line ending (NOT off, Equals) and the writer re-emits
        // that form, so an untouched OK must keep it verbatim.
        // Toggling NOT breaks the sacrificial tail, but the
        // loader returns the merged colon to the text at the
        // canonical tail too, so the sibling edit — and typing
        // the spelling in fresh — are exact.
        let line = "IF CLIPBOARD EQUALS : text : :";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let draft = IfClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(draft.clipboard_text, "text :");
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
        let draft = IfClipDraft {
            not_equal: true,
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "IF CLIPBOARD EQUALS : text : : 1 : 0");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(IfClipboardCommand {
            compared_text: "orig".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        IfClipDraft {
            clipboard_text: "text :".into(),
            ..Default::default()
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IfClip(ref f) if f.compared_text == "text :"
        ));
    }

    #[test]
    fn if_clip_greater_than_refuses_text_that_can_never_match() {
        // Playback's GreaterThan parses BOTH sides as numbers and
        // the flag is false whenever either side fails to parse —
        // and nothing is greater than NaN or +Infinity — so a
        // non-numeric / NaN / +Infinity compared text makes the
        // condition constant (always false, or always true under
        // NOT) no matter what the clipboard holds. The dialog used
        // to accept such text silently on a fresh insert or a mode
        // switch. Refuse it while the dialog is still open; an
        // untouched stored one stays saveable (NOT toggle included)
        // so a plain OK is not trapped.
        for bad in ["abc", " ", "NaN", "Infinity", "1e999", "1.2.3", "--5"] {
            let cmd = shared(IfClipboardCommand {
                compared_text: "x".into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::Equals,
            });
            let result = IfClipDraft {
                clipboard_text: bad.into(),
                not_equal: false,
                compare_mode: 2,
            }
            .commit(&cmd);
            assert!(
                matches!(
                    result,
                    Err(DialogReject::MessageFocused { text, focus: "clip" })
                        if text.contains("number")
                ),
                "GreaterThan {bad:?} must be rejected, got {result:?}"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfClip(ref f)
                    if f.compared_text == "x"
                        && f.compare_type == ClipboardCompareType::Equals
            ));
        }
        // Switching a stored non-numeric text into GreaterThan
        // while keeping the text rejects too — only the stored
        // text+mode combination is exempt.
        let cmd = shared(IfClipboardCommand {
            compared_text: "abc".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        assert!(matches!(
            IfClipDraft {
                clipboard_text: "abc".into(),
                not_equal: false,
                compare_mode: 2,
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused { focus: "clip", .. })
        ));
        // Every numeric spelling playback accepts saves, including
        // -Infinity (any numeric clipboard is greater than it).
        let cmd = shared(IfClipboardCommand {
            compared_text: "x".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        for good in ["2.5", " 2.5 ", "+3", "1,000", "1e3", ".5", "-Infinity"] {
            IfClipDraft {
                clipboard_text: good.into(),
                not_equal: false,
                compare_mode: 2,
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("GreaterThan {good:?} must save, got {e:?}"));
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfClip(ref f)
                    if f.compared_text == good
                        && f.compare_type == ClipboardCompareType::GreaterThan
            ));
        }
        // An untouched stored GreaterThan non-numeric text survives
        // OK and a NOT-only toggle; editing it to another
        // non-numeric text rejects, editing it to a number saves.
        for stored in ["abc", "NaN"] {
            let cmd = shared(IfClipboardCommand {
                compared_text: stored.into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::GreaterThan,
            });
            let d = IfClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            d.commit(&cmd).unwrap();
            let d = IfClipDraft {
                not_equal: true,
                ..d
            };
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfClip(ref f)
                    if f.compared_text == stored && f.not_equals
            ));
            assert!(matches!(
                IfClipDraft {
                    clipboard_text: "xyz".into(),
                    not_equal: true,
                    compare_mode: 2,
                }
                .commit(&cmd),
                Err(DialogReject::MessageFocused { focus: "clip", .. })
            ));
            IfClipDraft {
                clipboard_text: "5".into(),
                not_equal: true,
                compare_mode: 2,
            }
            .commit(&cmd)
            .unwrap();
        }
        // Non-numeric text stays fine in the text modes.
        let cmd = shared(IfClipboardCommand {
            compared_text: "x".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        for mode in [0, 1] {
            IfClipDraft {
                clipboard_text: "abc".into(),
                not_equal: false,
                compare_mode: mode,
            }
            .commit(&cmd)
            .unwrap();
        }
    }

    #[test]
    fn escaped_fields_reject_unrepresentable_spellings() {
        // MESSAGE BOX / IF MESSAGE (escaped last fields, loader
        // re-joins the tail) and IF CLIPBOARD (escaped middle
        // field) share the literal-spelling rejects: " :: " /
        // "{#crlf#}" unescape to " : " / a line break. A trailing
        // " :", a lone ":" and the overlapping " : : " are
        // representable in all three now: the last-field writer
        // appends a sacrificial " :" for the loader strip, and
        // IF CLIPBOARD's loader returns the merged colon to the
        // text while its writer picks an overlapping encoding
        // verified against the flag tail.
        for bad in ["a :: b", "x{#crlf#}y"] {
            let mb = shared(MessageBoxCommand {
                message_text: "orig".into(),
            });
            assert!(
                matches!(
                    MessageBoxDraft {
                        message_text: bad.into(),
                    }
                    .commit(&mb),
                    Err(DialogReject::Message(_))
                ),
                "MESSAGE BOX {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&mb),
                EditDialogFields::MessageBox(ref f) if f.message_text == "orig"
            ));
            let im = shared(IfMessageCommand {
                message_text: "orig".into(),
            });
            assert!(
                matches!(
                    IfMessageDraft {
                        message_text: bad.into(),
                    }
                    .commit(&im),
                    Err(DialogReject::Message(_))
                ),
                "IF MESSAGE {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&im),
                EditDialogFields::IfMessage(ref f) if f.message_text == "orig"
            ));
            let ic = shared(IfClipboardCommand {
                compared_text: "orig".into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::Equals,
            });
            assert!(
                matches!(
                    IfClipDraft {
                        clipboard_text: bad.into(),
                        ..Default::default()
                    }
                    .commit(&ic),
                    Err(DialogReject::Message(_))
                ),
                "IF CLIPBOARD {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&ic),
                EditDialogFields::IfClip(ref f) if f.compared_text == "orig"
            ));
        }
        // A trailing NUL is representable in the last fields now:
        // the writer shields it behind the sacrificial suffix, so
        // it reloads exactly instead of vanishing as line-boundary
        // padding (IF CLIPBOARD's middle field always carried it,
        // sitting before the flag separators).
        for entered in ["abc\0", "abc\0 "] {
            // MESSAGE BOX / IF MESSAGE trim first, so the second
            // spelling stores the same trailing-NUL text.
            let mb = shared(MessageBoxCommand {
                message_text: "orig".into(),
            });
            MessageBoxDraft {
                message_text: entered.into(),
            }
            .commit(&mb)
            .unwrap_or_else(|e| panic!("MESSAGE BOX {entered:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&mb),
                EditDialogFields::MessageBox(ref f) if f.message_text == "abc\0"
            ));
            let line = lock_command(&mb).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
            let im = shared(IfMessageCommand {
                message_text: "orig".into(),
            });
            IfMessageDraft {
                message_text: entered.into(),
            }
            .commit(&im)
            .unwrap_or_else(|e| panic!("IF MESSAGE {entered:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&im),
                EditDialogFields::IfMessage(ref f) if f.message_text == "abc\0"
            ));
            let line = lock_command(&im).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }
        // Representable neighbours stay accepted, trailing " :"
        // and lone ":" included. MESSAGE BOX / IF MESSAGE trim
        // (so "foo : " stores "foo :"); IF CLIPBOARD stores
        // verbatim, trailing space included.
        for ok in ["a : b", "a : : b", "a : :: b", "a ::", ":: b", "foo :", ":"] {
            let mb = shared(MessageBoxCommand {
                message_text: String::new(),
            });
            MessageBoxDraft {
                message_text: ok.into(),
            }
            .commit(&mb)
            .unwrap();
            assert!(matches!(
                fields(&mb),
                EditDialogFields::MessageBox(ref f) if f.message_text == ok
            ));
            let im = shared(IfMessageCommand {
                message_text: String::new(),
            });
            IfMessageDraft {
                message_text: ok.into(),
            }
            .commit(&im)
            .unwrap();
            assert!(matches!(
                fields(&im),
                EditDialogFields::IfMessage(ref f) if f.message_text == ok
            ));
        }
        let ic = shared(IfClipboardCommand {
            compared_text: String::new(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Equals,
        });
        for ok in [
            "a : b", "a : :: b", "foo : ", "a ::", ":: b", ":", "abc\0", "a : : b", "foo :",
            "a : : 1",
        ] {
            IfClipDraft {
                clipboard_text: ok.into(),
                ..Default::default()
            }
            .commit(&ic)
            .unwrap();
            assert!(matches!(
                fields(&ic),
                EditDialogFields::IfClip(ref f) if f.compared_text == ok
            ));
        }
        // The same spellings stay exact under a non-default
        // NOT/compare tail, judged against that tail.
        for (ok, not_equal, compare_mode) in [
            ("foo :", true, 0),
            ("foo :", false, 1),
            ("a : : 1", true, 1),
            ("a : : b :", false, 0),
        ] {
            let ic = shared(IfClipboardCommand {
                compared_text: "orig".into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::Equals,
            });
            IfClipDraft {
                clipboard_text: ok.into(),
                not_equal,
                compare_mode,
            }
            .commit(&ic)
            .unwrap_or_else(|e| panic!("IF CLIPBOARD {ok:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&ic),
                EditDialogFields::IfClip(ref f)
                    if f.compared_text == ok && f.not_equals == not_equal
            ));
            let line = lock_command(&ic).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line, "{ok:?}");
        }
    }

    #[test]
    fn if_clip_test_evaluates_effective_fields() {
        let host = MockHost::new();
        host.clipboard_set_text("hello world");
        let cmd = shared(IfClipboardCommand {
            compared_text: "hello".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Contains,
        });
        let d = IfClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        let hooks = EditDialogHooks::default();
        assert_eq!(d.test(&cmd, &host, &hooks, &NoFocus), Some(true));
        // not_equals flips it.
        let d = IfClipDraft {
            not_equal: true,
            ..d
        };
        assert_eq!(d.test(&cmd, &host, &hooks, &NoFocus), Some(false));

        // A rejected save still evaluates the STORED values — use a
        // fresh command so the earlier successful Test didn't persist
        // `not_equals` (the specified Test button saves like OK does).
        let cmd = shared(IfClipboardCommand {
            compared_text: "hello".into(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Contains,
        });
        let bad = IfClipDraft {
            clipboard_text: String::new(),
            compare_mode: 0,
            ..Default::default()
        };
        assert_eq!(bad.test(&cmd, &host, &hooks, &NoFocus), Some(true));
    }

    // -- IF ITERATION -------------------------------------------------------

    #[test]
    fn if_cur_iter_load_clamps_and_apply_writes_both() {
        let cmd = shared(IfCurIterCommand {
            iteration_number: 500_000, // outside NumericUpDown range -> clamps
            mod_flag: true,
        });
        let d = IfCurIterDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.iteration, 100_000);
        assert!(d.mod_check);

        let d = IfCurIterDraft {
            iteration: 7,
            iteration_text: "7".into(),
            mod_check: false,
        };
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IfCurIter(ref f)
                if f.iteration_number == 7 && !f.mod_flag
        ));
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF ITERATION EQUALS : 7 : 0"
        );
    }

    #[test]
    fn if_cur_iter_out_of_range_stored_kept_on_untouched_ok() {
        // A stored number outside 1..=100000 loads clamped for
        // display, but playback uses the stored value itself — an
        // untouched OK (or one only toggling MOD) must not silently
        // rewrite it to the bound. Edited text clamps as before.
        for stored in [0_i64, -5, 500_000] {
            let cmd = shared(IfCurIterCommand {
                iteration_number: stored,
                mod_flag: false,
            });
            let mut d = IfCurIterDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(
                d.iteration,
                stored.clamp(IF_ITER_MIN, IF_ITER_MAX),
                "stored {stored} clamps for display"
            );
            d.mod_check = true; // toggling MOD alone keeps the number
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IfCurIter(ref f)
                    if f.iteration_number == stored && f.mod_flag
            ));
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                format!("IF ITERATION EQUALS : {stored} : 1")
            );
        }
        // Editing the text opts back into parse-and-clamp.
        let cmd = shared(IfCurIterCommand {
            iteration_number: 500_000,
            mod_flag: false,
        });
        let mut d = IfCurIterDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.iteration_text = "500001".into();
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IfCurIter(ref f) if f.iteration_number == IF_ITER_MAX
        ));
    }

    #[test]
    fn if_cur_iter_typed_below_minimum_rejects_instead_of_clamping_to_one() {
        // Typed text below the 1..=100000 range must not silently
        // clamp to 1: that turns a never-matching iteration (or a
        // stored 0 the user retyped verbatim) into a first-iteration
        // match. An untouched out-of-range stored value still keeps
        // via its clamped display text (previous test), a fraction
        // at or above 1 still truncates, and over-max still clamps.
        for stored in [3_i64, 0] {
            for text in ["0", "-5", "0.5", " 0 "] {
                let cmd = shared(IfCurIterCommand {
                    iteration_number: stored,
                    mod_flag: false,
                });
                let mut d = IfCurIterDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
                d.iteration_text = text.into();
                assert_eq!(
                    d.commit(&cmd),
                    Err(DialogReject::InvalidNumber("Iteration number")),
                    "stored {stored}, typed {text:?}"
                );
                assert!(matches!(
                    fields(&cmd),
                    EditDialogFields::IfCurIter(ref f)
                        if f.iteration_number == stored
                ));
            }
        }
        let cmd = shared(IfCurIterCommand {
            iteration_number: 3,
            mod_flag: false,
        });
        let mut d = IfCurIterDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.iteration_text = "1.9".into();
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IfCurIter(ref f) if f.iteration_number == 1
        ));
    }

    #[test]
    fn if_cur_iter_eval_condition_semantics() {
        let eq = IfCurIterCommand {
            iteration_number: 3,
            mod_flag: false,
        };
        // iteration is 0-based; +1 == IterationNumber.
        assert_eq!(eq.eval_condition(None), Some(false)); // empty stack
        assert_eq!(eq.eval_condition(Some(2)), Some(true));
        assert_eq!(eq.eval_condition(Some(1)), Some(false));

        let md = IfCurIterCommand {
            iteration_number: 3,
            mod_flag: true,
        };
        assert_eq!(md.eval_condition(Some(2)), Some(true)); // (2+1)%3==0
        assert_eq!(md.eval_condition(Some(0)), Some(false));
        // MOD with IterationNumber 0 -> C# DivideByZero -> None (error).
        let zero = IfCurIterCommand {
            iteration_number: 0,
            mod_flag: true,
        };
        assert_eq!(zero.eval_condition(Some(0)), None);
        assert_eq!(zero.eval_condition(None), Some(false));
    }

    // -- IF MESSAGE ---------------------------------------------------------

    #[test]
    fn if_message_trims_and_tests_via_playback_host() {
        let mut host = MockHost::new();
        host.confirm_yes_no_result = true;
        let cmd = shared(IfMessageCommand {
            message_text: "old".into(),
        });
        let mut d = IfMessageDraft {
            message_text: "  continue?  ".into(),
        };
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IfMessage(ref f) if f.message_text == "continue?"
        ));
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF MESSAGE : continue?"
        );

        let hooks = EditDialogHooks::default();
        d.message_text = "   ".into();
        // Rejected save -> OLD stored value is what gets prompted.
        assert_eq!(d.test(&cmd, &host, &hooks, &NoFocus), Some(true));
        let calls = host.calls_named("confirm_yes_no");
        assert_eq!(calls.len(), 1);
        assert!(calls[0].args.contains("continue?"));
    }

    // -- LABEL / MESSAGE BOX -----------------------------------------------

    /// Tabbing away from a text field while its context menu is open
    /// must close the menu, like the combo dropdown and the calendar
    /// popup close when focus leaves their field. The menu owns the
    /// keyboard while open, so without the close Tab moves focus to
    /// another control under a still-open, still-clickable menu:
    /// Escape then cancels the whole dialog instead of dismissing
    /// the menu, and arrows/Enter/typing act on the newly focused
    /// control while the menu hangs over it.
    #[test]
    fn text_field_context_menu_closes_on_tab_away() {
        // Real-component body: run it on the shared UI thread
        // (see ui_test_harness) so the Slint platform/event
        // loop is initialized once for the whole suite.
        crate::ui_test_harness::run_on_ui_thread(text_field_context_menu_closes_on_tab_away_body);
    }

    fn text_field_context_menu_closes_on_tab_away_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = EditLabelForm::new().unwrap();
        let ok = std::rc::Rc::new(std::cell::Cell::new(0));
        let cancel = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let ok = ok.clone();
            form.on_ok_pressed(move || ok.set(ok.get() + 1));
            let cancel = cancel.clone();
            form.on_cancel_pressed(move || cancel.set(cancel.get() + 1));
        }
        form.set_label_name("hello".into());
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        let key = |form: &EditLabelForm, text: slint::SharedString| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            pump();
        };
        let click = |form: &EditLabelForm, x: f32, y: f32, button: PointerEventButton| {
            let pos = slint::LogicalPosition::new(x, y);
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button,
            });
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button,
            });
            pump();
        };
        // The label field sits at client (156,147); +32px caption.
        // Right-press inside it opens the context menu at the
        // pointer, so the menu's top-left is (170,189) and its
        // "Cut" row centre is (255,229) — empty dialog background
        // underneath.
        // Positive control: the menu really opens and owns the
        // keyboard — its Cut mnemonic cuts the selected text
        // (typing "t" into the field would replace the selection
        // with "t" instead of emptying it).
        click(&form, 170.0, 189.0, PointerEventButton::Right);
        key(&form, "t".into());
        assert_eq!(
            form.get_label_name().as_str(),
            "",
            "context menu Cut mnemonic must cut the selection"
        );
        // Restore the text and reopen the menu, then Tab away: the
        // menu must close. Clicking where its "Cut" row was must
        // not activate it (the selection is still the whole text,
        // so a hung-open menu would cut it to empty).
        form.set_label_name("hello".into());
        form.invoke_focus_primary();
        pump();
        click(&form, 170.0, 189.0, PointerEventButton::Right);
        key(&form, Key::Tab.into());
        click(&form, 255.0, 229.0, PointerEventButton::Left);
        assert_eq!(
            form.get_label_name().as_str(),
            "hello",
            "Tab away must close the text context menu"
        );
        assert_eq!(ok.get(), 0, "the probe must not commit the dialog");
        // With the menu closed, Escape reaches the dialog scope
        // again and cancels.
        key(&form, Key::Escape.into());
        assert_eq!(
            cancel.get(),
            1,
            "Escape must cancel after tabbing out of the open menu"
        );
        form.hide().unwrap();
    }

    /// The text-field context menu is a native menu like the main /
    /// context / popup menus, whose keyboard contract includes
    /// Home/End (first/last selectable row) and PageUp/PageDown
    /// (a page of selectable rows, clamped; from no highlight
    /// PageDown lands on the first row, PageUp on the last — see
    /// `popup_nav`). This menu only answered Up/Down, so a
    /// keyboard-only user could not jump to Select All with End.
    #[test]
    fn text_field_context_menu_home_end_page_keys() {
        crate::ui_test_harness::run_on_ui_thread(text_field_context_menu_home_end_page_keys_body);
    }

    fn text_field_context_menu_home_end_page_keys_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = EditLabelForm::new().unwrap();
        form.set_label_name("hello".into());
        form.show().unwrap();
        pump();
        let key = |form: &EditLabelForm, text: slint::SharedString| {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            pump();
        };
        let open_menu = |form: &EditLabelForm| {
            // Label field at client (156,147) + 32px caption, as in
            // `text_field_context_menu_closes_on_tab_away`.
            let pos = slint::LogicalPosition::new(170.0, 189.0);
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Right,
            });
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Right,
            });
            pump();
        };
        // End -> Select All: collapse the selection first so the
        // typed replacement only empties the field if Select All
        // really ran.
        form.invoke_focus_primary();
        pump();
        key(&form, Key::End.into());
        open_menu(&form);
        key(&form, Key::End.into());
        key(&form, Key::Return.into());
        key(&form, "x".into());
        assert_eq!(
            form.get_label_name().as_str(),
            "x",
            "End in the text context menu must highlight Select All"
        );
        // Home -> first row (Undo): End then Home then Down,Down
        // lands on Copy (text untouched); without Home the Downs
        // wrap from Select All through Undo to Cut (text emptied).
        form.set_label_name("hello".into());
        form.invoke_focus_primary();
        pump();
        open_menu(&form);
        key(&form, Key::End.into());
        key(&form, Key::Home.into());
        key(&form, Key::DownArrow.into());
        key(&form, Key::DownArrow.into());
        key(&form, Key::Return.into());
        assert_eq!(
            form.get_label_name().as_str(),
            "hello",
            "Home in the text context menu must highlight the first row"
        );
        // PageDown from a highlighted row pages to the last
        // selectable row (fewer rows than a page): Down highlights
        // Undo, PageDown must reach Select All.
        form.invoke_focus_primary();
        pump();
        key(&form, Key::End.into());
        open_menu(&form);
        key(&form, Key::DownArrow.into());
        key(&form, Key::PageDown.into());
        key(&form, Key::Return.into());
        key(&form, "y".into());
        assert_eq!(
            form.get_label_name().as_str(),
            "y",
            "PageDown in the text context menu must page to Select All"
        );
        // PageUp from no highlight lands on the last row.
        form.set_label_name("hello".into());
        form.invoke_focus_primary();
        pump();
        key(&form, Key::End.into());
        open_menu(&form);
        key(&form, Key::PageUp.into());
        key(&form, Key::Return.into());
        key(&form, "z".into());
        assert_eq!(
            form.get_label_name().as_str(),
            "z",
            "PageUp with no highlight must land on Select All"
        );
        form.hide().unwrap();
    }

    /// The text-field context menu's keys are bare keys, like the
    /// main context menu's (Ctrl/Alt/Meta reject, Shift only
    /// reaches type-ahead): Ctrl/Alt/Shift/Win + Up/Down/
    /// Home/End/PageUp/PageDown must not move the highlight,
    /// modified Return/Space must not activate the highlighted
    /// row (Ctrl+Return used to Cut/Paste), and modified Escape
    /// must not dismiss the menu. Mnemonics keep allowing Shift
    /// (uppercase letter), as before.
    #[test]
    fn text_field_context_menu_modified_chords_do_not_act() {
        crate::ui_test_harness::run_on_ui_thread(
            text_field_context_menu_modified_chords_do_not_act_body,
        );
    }

    fn text_field_context_menu_modified_chords_do_not_act_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = EditLabelForm::new().unwrap();
        form.set_label_name("hello".into());
        form.show().unwrap();
        pump();
        fn press(form: &EditLabelForm, text: slint::SharedString) {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        fn release(form: &EditLabelForm, text: slint::SharedString) {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        let key = |form: &EditLabelForm, text: slint::SharedString| {
            press(form, text.clone());
            release(form, text);
            pump();
        };
        let chord = |form: &EditLabelForm, modifier: Key, k: Key| {
            press(form, modifier.into());
            key(form, k.into());
            release(form, modifier.into());
            pump();
        };
        let open_menu = |form: &EditLabelForm| {
            // Label field at client (156,147) + 32px caption, as in
            // `text_field_context_menu_closes_on_tab_away`. The
            // whole text is selected, so Cut empties the field.
            form.set_label_name("hello".into());
            form.invoke_focus_primary();
            pump();
            let pos = slint::LogicalPosition::new(170.0, 189.0);
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Right,
            });
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Right,
            });
            pump();
        };

        // Modified navigation must not move the highlight: bare
        // Down,Down afterwards still lands on Cut.
        open_menu(&form);
        for modifier in [Key::Control, Key::Alt, Key::Shift, Key::Meta] {
            chord(&form, modifier, Key::DownArrow);
            chord(&form, modifier, Key::UpArrow);
            chord(&form, modifier, Key::End);
            chord(&form, modifier, Key::Home);
            chord(&form, modifier, Key::PageDown);
            chord(&form, modifier, Key::PageUp);
        }
        key(&form, Key::DownArrow.into());
        key(&form, Key::DownArrow.into());
        key(&form, Key::Return.into());
        assert_eq!(
            form.get_label_name().as_str(),
            "",
            "modified nav keys must not move the menu highlight"
        );

        // Modified Return/Space must not activate Cut; bare
        // Return still does.
        open_menu(&form);
        key(&form, Key::DownArrow.into());
        key(&form, Key::DownArrow.into());
        for modifier in [Key::Control, Key::Alt, Key::Shift, Key::Meta] {
            chord(&form, modifier, Key::Return);
            chord(&form, modifier, Key::Space);
            assert_eq!(
                form.get_label_name().as_str(),
                "hello",
                "modified Return/Space must not activate the menu row"
            );
        }
        key(&form, Key::Return.into());
        assert_eq!(
            form.get_label_name().as_str(),
            "",
            "bare Return must still activate the highlighted row"
        );

        // Modified Escape must not dismiss the menu: the Cut
        // mnemonic still reaches it afterwards.
        open_menu(&form);
        for modifier in [Key::Control, Key::Alt, Key::Shift, Key::Meta] {
            chord(&form, modifier, Key::Escape);
        }
        key(&form, "t".into());
        assert_eq!(
            form.get_label_name().as_str(),
            "",
            "modified Escape must not close the text context menu"
        );
        form.hide().unwrap();
    }

    /// `EditIfClipForm.txClipboardText` is multiline with
    /// `AcceptsReturn` unset (false): bare Enter activates the
    /// AcceptButton, so Ctrl+Enter is the only keyboard way to
    /// insert a newline (WinForms `TextBox.AcceptsReturn`). The
    /// same holds for the multiline `PromptForm` field; every
    /// multiline field goes through `DlgEdit`, so the chord is
    /// handled there. Alt/Win+Enter must neither insert nor
    /// commit.
    #[test]
    fn multiline_ctrl_enter_inserts_newline_without_committing() {
        crate::ui_test_harness::run_on_ui_thread(
            multiline_ctrl_enter_inserts_newline_without_committing_body,
        );
    }

    fn multiline_ctrl_enter_inserts_newline_without_committing_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = EditIfClipForm::new().unwrap();
        let ok = std::rc::Rc::new(std::cell::Cell::new(0));
        {
            let ok = ok.clone();
            form.on_ok_pressed(move || ok.set(ok.get() + 1));
        }
        wire_if_clip_ctrl_enter(&form);
        form.set_clipboard_text("hello".into());
        form.show().unwrap();
        pump();
        form.invoke_focus_primary();
        pump();
        fn press(form: &EditIfClipForm, text: slint::SharedString) {
            form.window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        fn release(form: &EditIfClipForm, text: slint::SharedString) {
            form.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        let key = |form: &EditIfClipForm, text: slint::SharedString| {
            press(form, text.clone());
            release(form, text);
            pump();
        };
        let chord = |form: &EditIfClipForm, modifier: Key, k: Key| {
            press(form, modifier.into());
            key(form, k.into());
            release(form, modifier.into());
            pump();
        };
        // Collapse the select-all to the end, then Ctrl+Enter must
        // insert a newline at the caret without committing.
        key(&form, Key::End.into());
        chord(&form, Key::Control, Key::Return);
        key(&form, "x".into());
        assert_eq!(
            form.get_clipboard_text().as_str(),
            "hello\nx",
            "Ctrl+Enter must insert a newline in a multiline field"
        );
        assert_eq!(ok.get(), 0, "Ctrl+Enter must not commit the dialog");
        // Alt/Win+Enter are system chords: neither insert nor
        // commit. Shift+Enter keeps the native edit control's
        // newline (it is not a dialog key either).
        for modifier in [Key::Alt, Key::Meta] {
            chord(&form, modifier, Key::Return);
        }
        assert_eq!(form.get_clipboard_text().as_str(), "hello\nx");
        assert_eq!(ok.get(), 0, "modified Enter must not commit");
        chord(&form, Key::Shift, Key::Return);
        assert_eq!(form.get_clipboard_text().as_str(), "hello\nx\n");
        assert_eq!(ok.get(), 0, "Shift+Enter must not commit");
        // Ctrl+Enter with a selection replaces it, caret after the
        // newline: select-all, Ctrl+Enter, type -> "\ny".
        form.invoke_focus_primary();
        pump();
        chord(&form, Key::Control, Key::Return);
        key(&form, "y".into());
        assert_eq!(
            form.get_clipboard_text().as_str(),
            "\ny",
            "Ctrl+Enter must replace the selection with a newline"
        );
        assert_eq!(ok.get(), 0, "Ctrl+Enter must not commit the dialog");
        // Bare Enter still commits (AcceptsReturn=false).
        key(&form, Key::Return.into());
        assert_eq!(ok.get(), 1, "bare Enter must still commit");
        form.hide().unwrap();
    }

    #[test]
    fn label_and_message_box_trim_and_reject_blank() {
        let label = shared(LabelCommand {
            label_name: "top".into(),
        });
        LabelDraft {
            label_name: "  loop_start  ".into(),
        }
        .commit(&label)
        .unwrap();
        assert!(matches!(
            fields(&label),
            EditDialogFields::Label(ref f) if f.label_name == "loop_start"
        ));
        assert_eq!(
            LabelDraft {
                label_name: " ".into()
            }
            .commit(&label),
            Err(DialogReject::MessageFocused {
                text: INVALID_LABEL_MESSAGE,
                focus: "label",
            })
        );

        let mb = shared(MessageBoxCommand {
            message_text: "hi".into(),
        });
        MessageBoxDraft {
            message_text: "  hello  ".into(),
        }
        .commit(&mb)
        .unwrap();
        assert!(matches!(
            fields(&mb),
            EditDialogFields::MessageBox(ref f) if f.message_text == "hello"
        ));
        assert_eq!(
            MessageBoxDraft {
                message_text: String::new()
            }
            .commit(&mb),
            Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "message",
            })
        );
    }

    #[test]
    fn untouched_padded_and_whitespace_text_survives_ok() {
        // Stored padding/blank lines and whitespace-only text are
        // real data: they round-trip through the macro file (the
        // lines below parse back byte-identically) and playback
        // shows/matches them exactly as stored. An untouched OK
        // must keep them instead of trimming the padding away or
        // rejecting the whitespace-only value as blank and trapping
        // the dialog. The form returns LF for a stored CRLF in the
        // multiline editors, and a space for a stored LF in the
        // single-line ones; both still count as untouched.
        for line in [
            "MESSAGE BOX :   hello  ",
            "MESSAGE BOX :    ",
            "IF MESSAGE :   continue?  ",
            "IF MESSAGE :    ",
            "COMMENT :    ",
            "LABEL :    ",
            "GOTO :    ",
        ] {
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(back.len(), 1, "{line:?}");
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }

        for (stored, from_form) in [
            ("  hello  ", "  hello  "),
            ("\r\nhello\r\n", "\nhello\n"),
            (" ", " "),
            ("\t", "\t"),
            (" \r\n ", " \n "),
            ("\u{00A0}", "\u{00A0}"),
        ] {
            let cmd = shared(MessageBoxCommand {
                message_text: stored.into(),
            });
            MessageBoxDraft {
                message_text: from_form.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("MESSAGE BOX stored {stored:?} untouched OK: {e:?}"));
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::MessageBox(ref f) if f.message_text == stored
                ),
                "MESSAGE BOX stored {stored:?} must be kept verbatim"
            );

            let cmd = shared(IfMessageCommand {
                message_text: stored.into(),
            });
            IfMessageDraft {
                message_text: from_form.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("IF MESSAGE stored {stored:?} untouched OK: {e:?}"));
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::IfMessage(ref f) if f.message_text == stored
                ),
                "IF MESSAGE stored {stored:?} must be kept verbatim"
            );
        }

        for (stored, from_form) in [
            ("   ", "   "),
            ("\t", "\t"),
            ("\u{00A0}", "\u{00A0}"),
            (" \r\n ", " \r  "),
        ] {
            let cmd = shared(CommentCommand {
                text: stored.into(),
            });
            CommentDraft {
                text: from_form.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("COMMENT stored {stored:?} untouched OK: {e:?}"));
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::Comment(ref f) if f.text == stored
                ),
                "COMMENT stored {stored:?} must be kept verbatim"
            );

            let cmd = shared(LabelCommand {
                label_name: stored.into(),
            });
            LabelDraft {
                label_name: from_form.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("LABEL stored {stored:?} untouched OK: {e:?}"));
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::Label(ref f) if f.label_name == stored
                ),
                "LABEL stored {stored:?} must be kept verbatim"
            );

            let cmd = shared(GotoCommand {
                label_name: stored.into(),
            });
            GotoDraft {
                label_name: from_form.into(),
                label_index: -1,
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("GOTO stored {stored:?} untouched OK: {e:?}"));
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::Goto(ref f) if f.label_name == stored
                ),
                "GOTO stored {stored:?} must be kept verbatim"
            );
        }

        // Newly entered blank text still rejects everywhere:
        // editing a stored whitespace value into different
        // whitespace, typing whitespace over a stored word, and
        // the empty insert default alike.
        let mb = shared(MessageBoxCommand {
            message_text: " ".into(),
        });
        for edited in ["  ", "\t", ""] {
            assert_eq!(
                MessageBoxDraft {
                    message_text: edited.into()
                }
                .commit(&mb),
                Err(DialogReject::MessageFocused {
                    text: INVALID_TEXT_MESSAGE,
                    focus: "message",
                }),
                "MESSAGE BOX edited blank {edited:?} must reject"
            );
        }
        let im = shared(IfMessageCommand {
            message_text: "continue?".into(),
        });
        assert!(matches!(
            IfMessageDraft {
                message_text: "   ".into()
            }
            .commit(&im),
            Err(DialogReject::MessageFocused {
                focus: "message",
                ..
            })
        ));
        let comment = shared(CommentCommand { text: " ".into() });
        for edited in ["  ", ""] {
            assert!(matches!(
                CommentDraft {
                    text: edited.into()
                }
                .commit(&comment),
                Err(DialogReject::MessageFocused {
                    focus: "comment",
                    ..
                })
            ));
        }
        let label = shared(LabelCommand {
            label_name: String::new(),
        });
        assert!(matches!(
            LabelDraft {
                label_name: "   ".into()
            }
            .commit(&label),
            Err(DialogReject::MessageFocused { focus: "label", .. })
        ));
        let goto = shared(GotoCommand {
            label_name: " ".into(),
        });
        for edited in ["  ", ""] {
            assert!(matches!(
                GotoDraft {
                    label_name: edited.into(),
                    label_index: -1,
                }
                .commit(&goto),
                Err(DialogReject::MessageFocused { focus: "label", .. })
            ));
        }
        // Every rejected commit left its command untouched.
        assert!(matches!(
            fields(&mb),
            EditDialogFields::MessageBox(ref f) if f.message_text == " "
        ));
        assert!(matches!(
            fields(&goto),
            EditDialogFields::Goto(ref f) if f.label_name == " "
        ));
    }

    // -- PLAY MACRO ----------------------------------------------------------

    #[test]
    fn untouched_unholdable_fields_stay_verbatim_on_ok() {
        // Same rule as the batch-2 dialogs: a stored value the
        // single-line field cannot hold (CR/LF, or a padded/quoted
        // path spelling) is not overwritten by the field's mangled
        // or healed spelling when OK leaves the field untouched —
        // the form hands an LF back as a space and keeps the CR.
        // Editing the field to a different value still wins.
        let cmd = shared(PlayMacroCommand {
            filename: "dir/child\r\nmacro.mcr".into(),
        });
        PlayMacroDraft {
            path: "dir/child\r macro.mcr".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlayMacro(ref f) if f.filename == "dir/child\r\nmacro.mcr"
        ));

        // Padded stored path (a file really named with a leading
        // space next to the macro) stays verbatim.
        let cmd = shared(PlayMacroCommand {
            filename: " child.mcr".into(),
        });
        PlayMacroDraft {
            path: " child.mcr".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlayMacro(ref f) if f.filename == " child.mcr"
        ));

        let cmd = shared(CommentCommand {
            text: "first\r\nsecond".into(),
        });
        CommentDraft {
            text: "first\r second".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Comment(ref f) if f.text == "first\r\nsecond"
        ));

        // LABEL/GOTO pair: both keep the stored spelling, so the
        // pair still matches after a no-op OK on either dialog.
        let cmd = shared(LabelCommand {
            label_name: " top\n".into(),
        });
        LabelDraft {
            label_name: " top ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Label(ref f) if f.label_name == " top\n"
        ));
        let cmd = shared(GotoCommand {
            label_name: " top\n".into(),
        });
        GotoDraft {
            label_name: " top ".into(),
            label_index: -1,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Goto(ref f) if f.label_name == " top\n"
        ));

        let cmd = shared(RasCommand {
            connection_name: "Office\nVPN".into(),
        });
        RasDraft {
            connection_name: "Office VPN".into(),
            connection_index: -1,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Ras(ref f) if f.connection_name == "Office\nVPN"
        ));

        // REPEAT prompt untouched while the count changes.
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 2;
        repeat.prompt_text = "How\r\nmany?".into();
        let cmd = shared(repeat);
        RepeatDraft {
            repeat_mode: 0,
            repeat_count: 3,
            repeat_count_text: "3".into(),
            prompt_text: "How\r many?".into(),
            random_upper_limit: 0,
            random_upper_limit_text: "0".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Repeat(ref f)
                if f.prompt_text == "How\r\nmany?" && f.repeat_count == 3
        ));

        // A stored URL spelling the field cannot hold stays
        // verbatim instead of becoming the space-mangled address;
        // playback's own control-character guard still applies.
        let cmd = shared(UrlCommand {
            url: "https://example.com/a\r\nb".into(),
        });
        UrlDraft {
            url: "https://example.com/a\r b".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Url(ref f) if f.url == "https://example.com/a\r\nb"
        ));

        // Editing the field itself still wins, healing included.
        let cmd = shared(PlayMacroCommand {
            filename: "dir/child\r\nmacro.mcr".into(),
        });
        PlayMacroDraft {
            path: "  \"other.mcr\"  ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlayMacro(ref f) if f.filename == "other.mcr"
        ));
    }

    #[test]
    fn play_macro_validates_blank_and_length() {
        let cmd = shared(PlayMacroCommand {
            filename: "a.mcr".into(),
        });
        let d = PlayMacroDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.path, "a.mcr");

        // Stray padding and a quoted "copy as path" spelling strip:
        // stored verbatim, both missed at playback.
        PlayMacroDraft {
            path: "  \"dir\\b.mcr\"  ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlayMacro(ref f) if f.filename == "dir\\b.mcr"
        ));
        // A quoted empty path is blank, not a two-character name.
        assert!(matches!(
            PlayMacroDraft {
                path: "\"\"".into()
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused { focus: "path", .. })
        ));
        // The length gate measures the stored (unquoted) path: a
        // 256-char path in quotes is accepted.
        let quoted_max = format!("\"{}\"", "a".repeat(256));
        PlayMacroDraft { path: quoted_max }.commit(&cmd).unwrap();

        assert_eq!(
            PlayMacroDraft { path: "   ".into() }.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "path",
            })
        );
        let long = format!("{}{}", "a".repeat(250), "b".repeat(10));
        assert_eq!(
            PlayMacroDraft { path: long }.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: PLAY_MACRO_PATH_TOO_LONG_MESSAGE,
                focus: "path",
            })
        );
    }

    #[test]
    fn play_macro_rejects_nul_anywhere_in_path() {
        // Regression: only a trailing NUL was refused, so an
        // interior NUL pasted into the dialog (or already stored
        // from a hand-edited file) was kept on OK — and playback
        // then inlined nothing silently, since no filesystem
        // allows a NUL in a file name. A stored NUL combined with
        // a spelling the field cannot hold (CR/LF, padding,
        // quotes) also slipped the gated trailing-NUL check on an
        // untouched OK. All refuse now, command untouched; a tab
        // or line break alone (legal file-name characters) stays
        // accepted, preserved verbatim when untouched.
        for stored in [
            "child\0evil.mcr",
            "\0child.mcr",
            "child.mcr\0",
            "\"child\0evil.mcr\"",
            " child\0evil.mcr ",
            "dir/child\0\r\nmacro.mcr",
        ] {
            let cmd = shared(PlayMacroCommand {
                filename: stored.into(),
            });
            // The form hands an LF back as a space, CR kept.
            let draft = PlayMacroDraft {
                path: stored.replace('\n', " "),
            };
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "stored {stored:?} must be rejected on untouched OK"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::PlayMacro(ref f) if f.filename == stored
            ));
        }
        // A NUL this OK introduces into a clean command refuses too.
        let cmd = shared(PlayMacroCommand {
            filename: "orig.mcr".into(),
        });
        assert!(matches!(
            PlayMacroDraft {
                path: "child\0evil.mcr".into()
            }
            .commit(&cmd),
            Err(DialogReject::Message(_))
        ));
        for ok in ["/tmp/my\tfile.mcr", "dir/child\r\nmacro.mcr"] {
            let cmd = shared(PlayMacroCommand {
                filename: ok.into(),
            });
            PlayMacroDraft {
                path: ok.replace('\n', " "),
            }
            .commit(&cmd)
            .unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::PlayMacro(ref f) if f.filename == ok
            ));
        }
    }

    #[test]
    fn play_macro_rejects_line_break_path() {
        // Same rule as the other path drafts: a picked macro file
        // whose name carries `\n` or a lone `\r` was silently
        // stored with the break rewritten to a space / stripped,
        // so playback inlined a different (or no) macro than the
        // one picked. The pasted-CRLF artefact still collapses
        // and a stored line-break path stays verbatim untouched.
        for bad in ["a\nb.mcr", "a\r\nb.mcr", "a\rb.mcr", "name\r"] {
            let cmd = shared(PlayMacroCommand {
                filename: "orig.mcr".into(),
            });
            assert!(
                matches!(
                    PlayMacroDraft { path: bad.into() }.commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "path", .. })
                ),
                "play-macro path {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::PlayMacro(ref f) if f.filename == "orig.mcr"
            ));
        }
        let cmd = shared(PlayMacroCommand {
            filename: "orig.mcr".into(),
        });
        PlayMacroDraft {
            path: "my\r macro.mcr".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlayMacro(ref f) if f.filename == "my macro.mcr"
        ));
    }

    #[test]
    fn single_line_fields_reject_line_breaks() {
        // Same silent mangling as the path/caption fields, in the
        // remaining single-line fields: a LABEL/GOTO name, RAS
        // connection name, REPEAT prompt or URL carrying a real
        // line break was stored with `\n` rewritten to a space and
        // a lone `\r` stripped — a GOTO then jumped to a label
        // that does not exist, RAS dialed a different connection,
        // and the URL opened a different address than shown.
        // Reject a freshly entered/picked break, leaving the
        // command untouched; the pasted-CRLF artefact still
        // collapses and a stored break stays verbatim untouched.
        for bad in ["top\rloop", "top\nloop", "top\r\nloop"] {
            let cmd = shared(LabelCommand {
                label_name: "orig".into(),
            });
            assert!(
                matches!(
                    LabelDraft {
                        label_name: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "label", .. })
                ),
                "label {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Label(ref f) if f.label_name == "orig"
            ));

            let cmd = shared(GotoCommand {
                label_name: "orig".into(),
            });
            assert!(
                matches!(
                    GotoDraft {
                        label_name: bad.into(),
                        label_index: -1,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "label", .. })
                ),
                "goto label {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Goto(ref f) if f.label_name == "orig"
            ));

            let cmd = shared(RasCommand {
                connection_name: "orig".into(),
            });
            assert!(
                matches!(
                    RasDraft {
                        connection_name: bad.into(),
                        connection_index: -1,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "connection",
                        ..
                    })
                ),
                "ras name {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Ras(ref f) if f.connection_name == "orig"
            ));

            let mut repeat = RepeatCommand::new();
            repeat.prompt_text = "orig".into();
            let cmd = shared(repeat);
            assert!(
                matches!(
                    RepeatDraft {
                        repeat_mode: 1,
                        repeat_count: 1,
                        repeat_count_text: "1".into(),
                        prompt_text: bad.into(),
                        random_upper_limit: 0,
                        random_upper_limit_text: "0".into(),
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "prompt",
                        ..
                    })
                ),
                "repeat prompt {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Repeat(ref f) if f.prompt_text == "orig"
            ));
        }
        for bad in [
            "https://example.com/a\rb",
            "https://example.com/a\nb",
            "https://exa\rmple.com/",
        ] {
            let cmd = shared(UrlCommand {
                url: "https://orig.example/".into(),
            });
            assert!(
                matches!(
                    UrlDraft { url: bad.into() }.commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "url", .. })
                ),
                "url {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Url(ref f) if f.url == "https://orig.example/"
            ));
        }
        // Paste artefact still collapses to the one space.
        let cmd = shared(LabelCommand {
            label_name: "orig".into(),
        });
        LabelDraft {
            label_name: "top\r loop".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Label(ref f) if f.label_name == "top loop"
        ));
        let cmd = shared(UrlCommand {
            url: "https://orig.example/".into(),
        });
        UrlDraft {
            url: "https://example.com/a\r b".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Url(ref f) if f.url == "https://example.com/a b"
        ));
        // A break at the trimmed LABEL field's end is padding the
        // dialog already removes, like a trailing space.
        let cmd = shared(LabelCommand {
            label_name: "orig".into(),
        });
        LabelDraft {
            label_name: "top\r".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Label(ref f) if f.label_name == "top"
        ));
        // Stored breaks stay verbatim on an untouched OK (the form
        // hands an LF back as a space, CR kept).
        let cmd = shared(GotoCommand {
            label_name: "top\r\nloop".into(),
        });
        GotoDraft {
            label_name: "top\r loop".into(),
            label_index: -1,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Goto(ref f) if f.label_name == "top\r\nloop"
        ));
        let cmd = shared(RasCommand {
            connection_name: "Office\rVPN".into(),
        });
        RasDraft {
            connection_name: "Office\rVPN".into(),
            connection_index: -1,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Ras(ref f) if f.connection_name == "Office\rVPN"
        ));
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 2;
        repeat.prompt_text = "How\r\nmany?".into();
        let cmd = shared(repeat);
        RepeatDraft {
            repeat_mode: 0,
            repeat_count: 3,
            repeat_count_text: "3".into(),
            prompt_text: "How\r many?".into(),
            random_upper_limit: 0,
            random_upper_limit_text: "0".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Repeat(ref f)
                if f.prompt_text == "How\r\nmany?" && f.repeat_count == 3
        ));
        let cmd = shared(UrlCommand {
            url: "https://example.com/a\rb".into(),
        });
        UrlDraft {
            url: "https://example.com/a\rb".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Url(ref f) if f.url == "https://example.com/a\rb"
        ));
    }

    #[test]
    fn play_macro_typed_replacement_char_stored_literally() {
        // Typed/pasted field text is UTF-8 by construction: a literal
        // U+FFFD in the field names a file really spelled that way
        // and is stored exactly as shown — the browse picker is the
        // only route that could silently substitute it for a
        // non-UTF-8 name, and that route rejects instead (see
        // `pick_browse_file_with` in the shell).
        let cmd = shared(PlayMacroCommand {
            filename: "a.mcr".into(),
        });
        PlayMacroDraft {
            path: "dir/\u{fffd}.mcr".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlayMacro(ref f) if f.filename == "dir/\u{fffd}.mcr"
        ));
    }

    // -- RAS -----------------------------------------------------------------

    #[test]
    fn ras_stores_verbatim_and_rejects_blank() {
        let cmd = shared(RasCommand {
            connection_name: "VPN".into(),
        });
        let d = RasDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.connection_name, "VPN");
        assert_eq!(d.connection_index, -1);

        // A blank name rejects instead of storing a no-op dial target;
        // a non-blank name still stores verbatim (spaces included).
        // Blank is the shared engine gate, not a plain trim: a name of
        // only zero-width / bidi-control / blank-placeholder chars
        // renders as an empty field, names no connection, and dials
        // nothing — the old trim check let it save.
        for blank in [
            "  ",
            "\u{200B}",
            " \u{200B}\u{FEFF} ",
            "\u{202A}\u{2066}",
            "\u{AD}",
            "\u{2800}",
            "\u{3164}",
        ] {
            assert!(
                RasDraft {
                    connection_name: blank.into(),
                    connection_index: 2,
                }
                .commit(&cmd)
                .is_err(),
                "blank-looking name {blank:?} must reject"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Ras(ref f) if f.connection_name == "VPN"
            ));
        }
        RasDraft {
            connection_name: " VPN ".into(),
            connection_index: 2,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Ras(ref f) if f.connection_name == " VPN "
        ));
        // Real names with internal spaces / non-ASCII still save.
        for real in ["Office VPN 2", "Kết nối nhà", "\u{2800}VPN"] {
            RasDraft {
                connection_name: real.into(),
                connection_index: -1,
            }
            .commit(&cmd)
            .unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Ras(ref f) if f.connection_name == real
            ));
        }
    }

    #[test]
    fn ras_preselect_matches_connection_name_case_exactly() {
        // The dial backends pass the stored name verbatim to tools
        // that look connections up by exact name (`nmcli connection
        // up id <name>`, `scutil --nc start <name>`), so a stored
        // "vpn" beside a listed "VPN" does not dial that connection.
        // The combo syncs its text from the preselected index
        // (`changed current-index`), so a case-insensitive preselect
        // rewrote the stored name to the listed spelling on open and
        // an untouched OK silently turned the non-dialing command
        // into a real dial (and dirtied a no-op edit). Only an exact
        // spelling preselects, like the GOTO label preselect;
        // explicitly picking the listed item still stores it.
        let values = vec!["Office".to_string(), "VPN".to_string()];

        let mut d = RasDraft {
            connection_name: "vpn".into(),
            connection_index: -1,
        };
        d.preselect(&values);
        assert_eq!(d.connection_index, -1);
        assert_eq!(d.connection_name, "vpn");

        // An exact spelling still preselects its item.
        let mut d = RasDraft {
            connection_name: "VPN".into(),
            connection_index: -1,
        };
        d.preselect(&values);
        assert_eq!(d.connection_index, 1);
    }

    #[test]
    fn ras_empty_phonebook_list_pins_w3_m1() {
        // T10 / audit w4 §4.7 (w3-edit-flow-e2e M1): `open_edit_ras`
        // fills `lstRASConnections` from its `ras_values` argument —
        // `dialog_shell` feeds it `ras_phonebook_connections()`
        // (pbk sections, plus nmcli/scutil enumeration off Windows).
        // When no connections exist at all the list is EMPTY: the combo
        // model is empty, the stored name never matches so
        // `connection_index` stays -1, and `SaveCommand` still stores
        // the combo text verbatim (no validation in the specified either).
        // This pins that empty-list behaviour so the green `ras_pbk_*`
        // helper tests can't mask a regression in the wiring.
        assert!(sorted_combo_values(Vec::new()).is_empty());
        // The preselection scan `open_edit_ras` runs
        // (`values.iter().position(...) -> None -> -1`) on an empty
        // list; `RasDraft::load` itself never sees the list.
        let cmd = shared(RasCommand {
            connection_name: "VPN".into(),
        });
        let d = RasDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.connection_name, "VPN");
        assert_eq!(d.connection_index, -1);
        // OK on the empty-list dialog still round-trips the stored name.
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Ras(ref f) if f.connection_name == "VPN"
        ));
        // Enumeration degrades to empty for a missing pbk file.
        assert!(ras_pbk::enum_sections_file(std::path::Path::new(
            "/nonexistent/definitely/missing/rasphone.pbk"
        ))
        .is_empty());
    }

    // -- REPEAT ---------------------------------------------------------------

    #[test]
    fn repeat_maps_all_six_fields_per_mode() {
        // Fixed-count round trip.
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 5;
        let shared_cmd = shared(cmd);
        let d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 0);
        assert_eq!(d.repeat_count, 5);

        // Several mode flags at once (hand-edited file): the dialog
        // shows the mode playback actually resolves — prompt first,
        // then clipboard, then random — and an unchanged OK keeps
        // the stored flag combination verbatim instead of silently
        // clearing the flags the radio group cannot show (see
        // `repeat_multiple_mode_flags_survive_untouched_ok`).
        // Saving still zeroes RepeatCount.
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 9;
        cmd.set_prompt_number_repeats(true);
        cmd.set_clipboard_number_repeats(true);
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = 42;
        let shared_cmd = shared(cmd);
        let d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 1);
        assert_eq!(d.random_upper_limit, 42);

        d.commit(&shared_cmd).unwrap();
        let guard = lock_command(&shared_cmd).unwrap();
        assert!(matches!(
            guard.edit_dialog_fields(),
            Some(EditDialogFields::Repeat(ref f))
                if f.prompt_number_repeats
                    && f.clipboard_number_repeats
                    && f.random_number_repeats
                    && f.repeat_count == 0 // setter zeroed it
                    && f.random_repeats_upper_limit == 42
        ));
        assert_eq!(
            guard.to_line(),
            "REPEAT : 0 : 1 : 1 : Enter the number of iterations: : 1 : 42"
        );
        drop(guard);

        // Clipboard + random (no prompt): clipboard is the mode
        // playback resolves, so it is the one shown.
        let mut cmd = RepeatCommand::new();
        cmd.set_clipboard_number_repeats(true);
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = 7;
        let shared_cmd = shared(cmd);
        let d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 2);
        d.commit(&shared_cmd).unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f)
                if f.clipboard_number_repeats
                    && !f.prompt_number_repeats
                    && f.random_number_repeats
                    && f.random_repeats_upper_limit == 7
        ));
    }

    #[test]
    fn repeat_prompt_mode_keeps_prompt_text() {
        let mut cmd = RepeatCommand::new();
        cmd.set_prompt_number_repeats(true);
        cmd.prompt_text = "How many?".into();
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 1);
        d.prompt_text = "Iterations:".into();
        d.repeat_count = 3; // ignored once prompt mode applies
        d.commit(&shared_cmd).unwrap();
        let guard = lock_command(&shared_cmd).unwrap();
        assert!(matches!(
            guard.edit_dialog_fields(),
            Some(EditDialogFields::Repeat(ref f))
                if f.prompt_number_repeats
                    && f.prompt_text == "Iterations:"
                    && f.repeat_count == 0
        ));
    }

    #[test]
    fn repeat_trailing_colon_loaded_prompt_survives_untouched_ok() {
        // A prompt ending in " :" loads from the sacrificial line
        // ending (random off, upper 0) and the writer re-emits
        // that form, so an untouched OK must keep it verbatim.
        // Switching to random breaks the sacrificial tail, but
        // the loader returns the merged colon to the prompt at
        // the canonical tail too, so the sibling edit — and
        // typing the spelling in fresh — are exact.
        let line = "REPEAT : 2 : 0 : 0 : prompt : :";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let draft = RepeatDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(draft.prompt_text, "prompt :");
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
        let draft = RepeatDraft {
            repeat_mode: 3,
            random_upper_limit: 5,
            random_upper_limit_text: "5".into(),
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "REPEAT : 0 : 0 : 0 : prompt : : 1 : 5");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(RepeatCommand::new());
        RepeatDraft {
            repeat_mode: 0,
            repeat_count: 2,
            repeat_count_text: "2".into(),
            prompt_text: "prompt :".into(),
            ..Default::default()
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "REPEAT : 2 : 0 : 0 : prompt : :"
        );
    }

    #[test]
    fn repeat_multiple_mode_flags_survive_untouched_ok() {
        // A hand-edited file can set several mode flags at once;
        // the loader carries them all and playback resolves one
        // (prompt > clipboard > random). The radio group can only
        // show that effective mode, so an untouched OK — or one
        // editing only the prompt text — must not silently clear
        // the other stored flags: that rewrote the serialized
        // line (no-op edit reads dirty) and lost them with no
        // undo entry. Picking a different radio still writes
        // exactly that one mode.
        let line = "REPEAT : 0 : 1 : 1 : How many? : 1 : 42";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let mut d = RepeatDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 1);
        d.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);

        d.prompt_text = "Iterations?".into();
        d.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "REPEAT : 0 : 1 : 1 : Iterations? : 1 : 42"
        );

        // Switching the radio opts back into the single-mode write.
        d.repeat_mode = 2;
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Repeat(ref f)
                if !f.prompt_number_repeats
                    && f.clipboard_number_repeats
                    && !f.random_number_repeats
        ));

        // Clipboard + random (no prompt): clipboard is effective
        // and both flags survive an untouched OK.
        let line = "REPEAT : 0 : 0 : 1 : How many? : 1 : 7";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let d = RepeatDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 2);
        d.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
    }

    #[test]
    fn repeat_rejects_zero_in_active_mode() {
        // Newly entered zeros reject: the stored values here are
        // nonzero, unlike the stored 0 kept untouched in
        // `repeat_stored_zero_survives_untouched_ok`.
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 5;
        let shared_cmd = shared(cmd);
        // mode 0 with count 0.
        assert_eq!(
            RepeatDraft {
                repeat_mode: 0,
                repeat_count: 0,
                repeat_count_text: "0".into(),
                ..Default::default()
            }
            .commit(&shared_cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_REPEAT_NUMBER_MESSAGE,
                focus: "count",
            })
        );
        let mut cmd = RepeatCommand::new();
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = 5;
        let shared_cmd = shared(cmd);
        // mode 3 with upper 0.
        assert_eq!(
            RepeatDraft {
                repeat_mode: 3,
                repeat_count: 0,
                random_upper_limit: 0,
                random_upper_limit_text: "0".into(),
                ..Default::default()
            }
            .commit(&shared_cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_REPEAT_NUMBER_MESSAGE,
                focus: "upper",
            })
        );
        // Prompt/clipboard modes have no zero gate.
        for mode in [1, 2] {
            RepeatDraft {
                repeat_mode: mode,
                repeat_count: 0,
                random_upper_limit: 0,
                ..Default::default()
            }
            .commit(&shared_cmd)
            .unwrap();
        }
    }

    #[test]
    fn repeat_rejects_zero_variants_and_ras_rejects_blank() {
        let shared_cmd = shared(RepeatCommand::new());
        for text in ["0.0", "00", " 0 ", "-5", "0.5"] {
            assert!(
                RepeatDraft {
                    repeat_mode: 0,
                    repeat_count_text: text.into(),
                    ..Default::default()
                }
                .commit(&shared_cmd)
                .is_err(),
                "repeat count {text:?} must reject like \"0\""
            );
            assert!(
                RepeatDraft {
                    repeat_mode: 3,
                    random_upper_limit_text: text.into(),
                    ..Default::default()
                }
                .commit(&shared_cmd)
                .is_err(),
                "random upper {text:?} must reject like \"0\""
            );
        }
        let ras = shared(RasCommand {
            connection_name: "VPN".into(),
        });
        for bad in ["", "  "] {
            assert!(RasDraft {
                connection_name: bad.into(),
                connection_index: -1,
            }
            .commit(&ras)
            .is_err());
        }
    }

    #[test]
    fn spin_text_invalid_rejects_instead_of_stale_value() {
        // E1: Repeat/IF Iteration bound only the int `value`, so
        // cleared/garbage text silently kept the old number on OK.
        let shared_cmd = shared(RepeatCommand::new());
        for text in ["", "abc", "1e3"] {
            assert_eq!(
                RepeatDraft {
                    repeat_mode: 0,
                    repeat_count: 5,
                    repeat_count_text: text.into(),
                    ..Default::default()
                }
                .commit(&shared_cmd),
                Err(DialogReject::InvalidNumber("Number of times to repeat")),
                "text {text:?}"
            );
        }
        // Group separators parse like decimal.Parse.
        RepeatDraft {
            repeat_mode: 0,
            repeat_count: 5,
            repeat_count_text: "1,000".into(),
            ..Default::default()
        }
        .commit(&shared_cmd)
        .unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f) if f.repeat_count == 1000
        ));
        // "0.0" parses to 0 and hits the same zero gate as "0".
        assert!(RepeatDraft {
            repeat_mode: 0,
            repeat_count: 5,
            repeat_count_text: "0.0".into(),
            ..Default::default()
        }
        .commit(&shared_cmd)
        .is_err());
        // Invalid text in the DISABLED mode's field must not wedge OK.
        RepeatDraft {
            repeat_mode: 1,
            repeat_count_text: "garbage".into(),
            random_upper_limit_text: "garbage".into(),
            ..Default::default()
        }
        .commit(&shared_cmd)
        .unwrap();

        // IF ITERATION.
        let shared_cmd = shared(IfCurIterCommand {
            iteration_number: 3,
            mod_flag: false,
        });
        assert_eq!(
            IfCurIterDraft {
                iteration: 3,
                iteration_text: "".into(),
                mod_check: false,
            }
            .commit(&shared_cmd),
            Err(DialogReject::InvalidNumber("Iteration number"))
        );
        IfCurIterDraft {
            iteration: 3,
            iteration_text: "2,000".into(),
            mod_check: false,
        }
        .commit(&shared_cmd)
        .unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::IfCurIter(ref f) if f.iteration_number == 2000
        ));
    }

    #[test]
    fn repeat_out_of_range_stored_kept_on_untouched_ok() {
        // `txtRepeatCount` range is 0..=100000 and
        // `txtRandomRepeatNumberUpperLimit` 0..=100, but the loader
        // accepts counts/limits past those bounds and playback
        // honours the stored values themselves (a random upper of
        // -1 is even legal: it draws 0). Load clamps for display;
        // an untouched OK must not silently rewrite the stored
        // value to the bound, like the IF ITERATION / WAIT timeout
        // preservation. Edited text parses and clamps as before.

        // Fixed-count mode: stored 200000 displays 100000, OK keeps
        // 200000; a negative stored count likewise survives instead
        // of wedging OK on the zero gate via the clamped "0".
        for stored in [200_000_i64, -5] {
            let mut cmd = RepeatCommand::new();
            cmd.repeat_count = stored;
            let shared_cmd = shared(cmd);
            let d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
            assert_eq!(d.repeat_mode, 0);
            assert_eq!(d.repeat_count, stored.clamp(0, REPEAT_COUNT_MAX));
            d.commit(&shared_cmd).unwrap();
            assert!(matches!(
                fields(&shared_cmd),
                EditDialogFields::Repeat(ref f) if f.repeat_count == stored
            ));
            assert_eq!(
                lock_command(&shared_cmd).unwrap().to_line(),
                format!("REPEAT : {stored} : 0 : 0 : Enter the number of iterations: : 0 : 0")
            );
        }

        // Random mode: stored upper 500 / -1 displays clamped, OK
        // keeps the stored limit (repeat_count stays 0 — the mode
        // setter zeroes it).
        for stored in [500_i64, -1] {
            let mut cmd = RepeatCommand::new();
            cmd.set_random_number_repeats(true);
            cmd.random_repeats_upper_limit = stored;
            let shared_cmd = shared(cmd);
            let d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
            assert_eq!(d.repeat_mode, 3);
            assert_eq!(d.random_upper_limit, stored.clamp(0, REPEAT_UPPER_MAX));
            d.commit(&shared_cmd).unwrap();
            assert!(matches!(
                fields(&shared_cmd),
                EditDialogFields::Repeat(ref f)
                    if f.random_number_repeats
                        && f.random_repeats_upper_limit == stored
            ));
        }

        // The inactive upper limit is preserved too: editing only
        // the prompt text in prompt mode must not clamp a stored
        // upper limit the user never touched.
        let mut cmd = RepeatCommand::new();
        cmd.set_prompt_number_repeats(true);
        cmd.random_repeats_upper_limit = 500;
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        d.prompt_text = "How many?".into();
        d.commit(&shared_cmd).unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f)
                if f.prompt_number_repeats
                    && f.prompt_text == "How many?"
                    && f.random_repeats_upper_limit == 500
        ));

        // Editing the numeric text opts back into parse-and-clamp.
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 200_000;
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        d.repeat_count_text = "200001".into();
        d.commit(&shared_cmd).unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f) if f.repeat_count == REPEAT_COUNT_MAX
        ));

        let mut cmd = RepeatCommand::new();
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = 500;
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        d.random_upper_limit_text = "501".into();
        d.commit(&shared_cmd).unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f)
                if f.random_repeats_upper_limit == REPEAT_UPPER_MAX
        ));
    }

    #[test]
    fn repeat_stored_zero_survives_untouched_ok() {
        // A stored count / random upper limit of exactly 0 is a
        // real loop the loader accepts and playback honours (zero
        // iterations; a random draw of 0), and a stored negative
        // already survives untouched above. The zero gate wedged
        // an untouched OK — and a sibling prompt-text edit — on
        // the stored 0, forcing a rewrite to a different loop,
        // like the stored INCREMENT CLIPBOARD 0. Keeping the
        // stored 0 while its field still shows the loaded "0"
        // must save; switching into a zero mode from another
        // stored mode, or typing a zero spelling, still rejects.
        let mut cmd = RepeatCommand::new();
        cmd.prompt_text = "How many?".into();
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 0);
        assert_eq!(d.repeat_count_text, "0");
        d.prompt_text = "Iterations?".into();
        d.commit(&shared_cmd).unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f)
                if f.repeat_count == 0 && f.prompt_text == "Iterations?"
        ));

        let mut cmd = RepeatCommand::new();
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = 0;
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        assert_eq!(d.repeat_mode, 3);
        assert_eq!(d.random_upper_limit_text, "0");
        d.prompt_text = "Iterations?".into();
        d.commit(&shared_cmd).unwrap();
        assert!(matches!(
            fields(&shared_cmd),
            EditDialogFields::Repeat(ref f)
                if f.random_number_repeats
                    && f.random_repeats_upper_limit == 0
                    && f.prompt_text == "Iterations?"
        ));

        // Switching a stored prompt-mode command (count 0) into
        // fixed-count mode is a newly entered zero, not a kept
        // one, and likewise for switching into random mode with
        // a stored upper limit of 0.
        let mut cmd = RepeatCommand::new();
        cmd.set_prompt_number_repeats(true);
        let shared_cmd = shared(cmd);
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        d.repeat_mode = 0;
        assert!(d.commit(&shared_cmd).is_err());

        let shared_cmd = shared(RepeatCommand::new());
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        d.repeat_mode = 3;
        assert!(d.commit(&shared_cmd).is_err());

        // A typed zero spelling on a stored 0 opts back into the
        // gate, like the other preserved fields.
        let shared_cmd = shared(RepeatCommand::new());
        let mut d = RepeatDraft::load(&*lock_command(&shared_cmd).unwrap()).unwrap();
        d.repeat_count_text = "0.0".into();
        assert!(d.commit(&shared_cmd).is_err());
    }

    // -- SHUTDOWN ---------------------------------------------------------------

    #[test]
    fn shutdown_maps_index_to_discriminant() {
        for (shut_type, index) in [(1, 0), (2, 1), (3, 2), (4, 3)] {
            let cmd = shared(ShutdownCommand { shut_type });
            let d = ShutdownDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(d.shut_index, index);
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::Shutdown(ref f) if f.shut_type == shut_type
            ));
        }
        // Out-of-range stored value shows the empty selection, not
        // the clamped last item (Lock).
        let cmd = shared(ShutdownCommand { shut_type: 9 });
        let d = ShutdownDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.shut_index, -1);
        // Index -1 on a stored 0 stores ShutType 0 like the
        // specified SelectedIndex arithmetic.
        let cmd = shared(ShutdownCommand { shut_type: 0 });
        ShutdownDraft { shut_index: -1 }.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Shutdown(ref f) if f.shut_type == 0
        ));
    }

    #[test]
    fn shutdown_out_of_range_survives_untouched_ok() {
        // A hand-edited file can store a ShutType outside 0..=4;
        // the loader carries it verbatim and playback treats it
        // as inert. Opening the dialog must not show it clamped
        // onto the last item (Lock) and an untouched OK must not
        // rewrite it to that item: that changed the serialized
        // line (no-op edit reads dirty, stored value lost with
        // no undo entry) and turned an inert line into a real
        // lock command. It shows the empty selection instead,
        // like a stored 0; picking an item opts back into the
        // index + 1 write.
        for stored in [9, 5, -5, i32::MIN, i32::MAX] {
            let cmd = shared(ShutdownCommand { shut_type: stored });
            let d = ShutdownDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(d.shut_index, -1, "stored {stored}");
            d.commit(&cmd).unwrap();
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::Shutdown(ref f) if f.shut_type == stored
                ),
                "stored {stored} must survive an untouched OK"
            );
        }
        // Editing the selection writes the picked discriminant.
        let cmd = shared(ShutdownCommand { shut_type: 9 });
        let mut d = ShutdownDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.shut_index = SHUTDOWN_INDEX_MAX;
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Shutdown(ref f) if f.shut_type == 4
        ));
        let cmd = shared(ShutdownCommand { shut_type: -5 });
        let mut d = ShutdownDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.shut_index = 0;
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::Shutdown(ref f) if f.shut_type == 1
        ));
    }

    /// A navigation key ends a live combo type-ahead search, like
    /// every other type-ahead surface (menu / context / popup /
    /// command list / launcher / Welcome): typing "r" lands on
    /// Reboot, Down moves to Log Off, and the next letter must
    /// start a fresh search instead of extending the stale "r"
    /// prefix — "re" jumped back to Reboot, silently undoing the
    /// arrow move and changing the field value. Space still
    /// extends a live search through the blank in "Log Off".
    #[test]
    fn shutdown_combo_nav_key_resets_type_ahead() {
        crate::ui_test_harness::run_on_ui_thread(
            shutdown_combo_nav_key_resets_type_ahead_body,
        );
    }

    fn shutdown_combo_nav_key_resets_type_ahead_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let form = EditShutdownForm::new().unwrap();
        form.set_shut_index(0);
        form.show().unwrap();
        pump();
        // Click the combo field (211,128,281x21 plus the caption)
        // to focus it without opening the dropdown.
        let pos = slint::LogicalPosition::new(300.0, 128.0 + 32.0 + 10.0);
        form.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        form.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        pump();
        let key = |form: &EditShutdownForm, text: &str| {
            form.window().dispatch_event(WindowEvent::KeyPressed {
                text: text.into(),
            });
            form.window().dispatch_event(WindowEvent::KeyReleased {
                text: text.into(),
            });
            pump();
        };
        // "r" type-ahead lands on Reboot; Down is an intervening
        // navigation move to Log Off.
        key(&form, "r");
        assert_eq!(form.get_shut_index(), 1, "r must land on Reboot");
        key(&form, slint::SharedString::from(Key::DownArrow).as_str());
        assert_eq!(form.get_shut_index(), 2, "Down must move to Log Off");
        // Fresh "e" matches nothing and leaves the arrow's pick
        // standing; extending the stale prefix to "re" would
        // jump back to Reboot.
        key(&form, "e");
        assert_eq!(
            form.get_shut_index(),
            2,
            "letter after a nav key must not extend the stale prefix"
        );
        // A live search still crosses the blank: "log o" stays on
        // Log Off (not Lock).
        for text in ["l", "o", "g", " ", "o"] {
            key(&form, text);
        }
        assert_eq!(form.get_shut_index(), 2, "log o must stay on Log Off");
        form.hide().unwrap();
    }

    // -- OPEN URL ---------------------------------------------------------------

    #[test]
    fn url_requires_http_and_strips_quoted_padded_paste() {
        let cmd = shared(UrlCommand {
            url: "https://a.b".into(),
        });
        let d = UrlDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.url, "https://a.b");

        // Regression: a URL pasted with stray surrounding spaces or
        // in a wrapping pair of double quotes was stored verbatim,
        // so the dirty spelling showed in the list/dialog and had
        // to be unwrapped again at playback. The paste artefacts
        // strip before storing, like the path dialogs.
        for (pasted, stored) in [
            ("  http://x  ", "http://x"),
            (
                "\"https://example.com/path?q=1\"",
                "https://example.com/path?q=1",
            ),
            ("  \" https://example.com \"  ", "https://example.com"),
            // A clean URL is stored unchanged.
            ("https://example.com/a?b=c#d", "https://example.com/a?b=c#d"),
            // Spaces and unicode/IDN in the address stay accepted.
            ("https://münchen.example/a b", "https://münchen.example/a b"),
            // An invisible char inside a real label (the ZWNJ a
            // Persian IDN label needs) and a trailing dot are not
            // a blank host.
            (
                "https://\u{645}\u{6CC}\u{200C}\u{634}\u{648}\u{62F}.example/",
                "https://\u{645}\u{6CC}\u{200C}\u{634}\u{648}\u{62F}.example/",
            ),
            // Joiners in the contexts IDNA allows them: ZWJ/ZWNJ
            // after an Indic virama (including the label-final
            // Malayalam chillu spelling) and ZWNJ between Syriac
            // letters, like the Persian label above.
            (
                "https://\u{915}\u{94D}\u{200D}\u{937}.example/",
                "https://\u{915}\u{94D}\u{200D}\u{937}.example/",
            ),
            (
                "https://\u{D15}\u{D4D}\u{200D}.example/",
                "https://\u{D15}\u{D4D}\u{200D}.example/",
            ),
            (
                "https://\u{712}\u{200C}\u{712}.example/",
                "https://\u{712}\u{200C}\u{712}.example/",
            ),
            ("https://example.com./", "https://example.com./"),
            // The fullwidth dot is an IDNA label separator, like
            // the ideographic full stop: it separates labels
            // rather than mapping onto a different host char, so
            // it stays accepted (unlike the fullwidth letters
            // below). A combining mark after a base letter, an
            // emoji label and a punycode label are likewise real
            // host spellings a browser opens as shown.
            (
                "https://example\u{FF0E}com/",
                "https://example\u{FF0E}com/",
            ),
            // The other IDNA label separators, and IDN spellings
            // compatibility mapping leaves alone: sharp s and
            // final sigma (deviations a browser keeps), an
            // upper-case IDN label (case folding is not a
            // different host), and ordinary katakana (unlike
            // its halfwidth form below). Compatibility-mapped
            // chars outside the host are data too: a circled
            // letter in the user name or path is percent-encoded
            // as shown, not mapped.
            (
                "https://example\u{FF61}com/",
                "https://example\u{FF61}com/",
            ),
            (
                "https://example\u{3002}com/",
                "https://example\u{3002}com/",
            ),
            ("https://stra\u{DF}e.example/", "https://stra\u{DF}e.example/"),
            ("https://ex\u{3C2}ample.example/", "https://ex\u{3C2}ample.example/"),
            ("https://M\u{DC}NCHEN.example/", "https://M\u{DC}NCHEN.example/"),
            (
                "https://\u{30AB}\u{30BF}\u{30AB}\u{30CA}.example/",
                "https://\u{30AB}\u{30BF}\u{30AB}\u{30CA}.example/",
            ),
            // The spelling a casefold-mapped host (below) opens
            // as, and Cherokee in either case: IDNA maps the
            // small Cherokee letters onto their capitals, which
            // is case folding, not a different host, like the
            // upper-case IDN label above.
            (
                "https://\u{3B1}\u{3B9}.example/",
                "https://\u{3B1}\u{3B9}.example/",
            ),
            (
                "https://\u{AB70}.example/",
                "https://\u{AB70}.example/",
            ),
            (
                "https://\u{13A0}.example/",
                "https://\u{13A0}.example/",
            ),
            (
                "https://\u{24D0}:pass@example.com/",
                "https://\u{24D0}:pass@example.com/",
            ),
            (
                "https://example.com/\u{24D0}",
                "https://example.com/\u{24D0}",
            ),
            (
                "https://e\u{301}xample.com/",
                "https://e\u{301}xample.com/",
            ),
            // A combining mark with a base in its label is real
            // spelling, whatever the base: a digit, hyphen or
            // underscore before it, a Devanagari consonant before
            // its spacing vowel sign, a Hebrew letter before its
            // point. Only a label *starting* with a mark rejects
            // (below). A mark in the user name or path is data a
            // browser percent-encodes, not a host label.
            ("https://1\u{301}.example/", "https://1\u{301}.example/"),
            ("https://-\u{301}.example/", "https://-\u{301}.example/"),
            ("https://_\u{301}.example/", "https://_\u{301}.example/"),
            (
                "https://\u{915}\u{93E}.example/",
                "https://\u{915}\u{93E}.example/",
            ),
            (
                "https://\u{5D0}\u{5B0}.example/",
                "https://\u{5D0}\u{5B0}.example/",
            ),
            ("https://\u{301}@example.com/", "https://\u{301}@example.com/"),
            ("https://example.com/\u{301}", "https://example.com/\u{301}"),
            ("https://\u{1F600}.example/", "https://\u{1F600}.example/"),
            (
                "https://xn--mnchen-3ya.de/",
                "https://xn--mnchen-3ya.de/",
            ),
            // Assigned symbols a browser opens as shown (the
            // snowman, the copyright sign), unlike the unassigned
            // code points below. A right-to-left label may carry
            // European digits (EN, including the extended
            // Arabic-Indic digits) or Arabic-Indic digits (AN),
            // just not both in one label (below); the two digit
            // kinds in different labels, a mixed Hebrew/Arabic
            // label, a neutral char inside an RTL label and a
            // mark after an RTL letter or digit are likewise
            // real spellings. A label with no RTL/AN char keeps
            // its neutrals anywhere (an underscore after an
            // accented letter, a digit after an emoji), and
            // unassigned or bidi-mixed text in the user name or
            // path is data a browser percent-encodes.
            ("https://\u{2603}.example/", "https://\u{2603}.example/"),
            ("https://\u{A9}.example/", "https://\u{A9}.example/"),
            (
                "https://\u{627}1.example/",
                "https://\u{627}1.example/",
            ),
            (
                "https://\u{627}\u{661}.example/",
                "https://\u{627}\u{661}.example/",
            ),
            (
                "https://\u{5D0}1.example/",
                "https://\u{5D0}1.example/",
            ),
            (
                "https://\u{5D0}\u{661}.example/",
                "https://\u{5D0}\u{661}.example/",
            ),
            (
                "https://\u{627}1\u{6F1}.example/",
                "https://\u{627}1\u{6F1}.example/",
            ),
            (
                "https://\u{627}1.\u{627}\u{661}.example/",
                "https://\u{627}1.\u{627}\u{661}.example/",
            ),
            (
                "https://\u{5D0}\u{627}.example/",
                "https://\u{5D0}\u{627}.example/",
            ),
            (
                "https://\u{5D0}_\u{5D0}.example/",
                "https://\u{5D0}_\u{5D0}.example/",
            ),
            (
                "https://\u{627}\u{661}\u{64B}.example/",
                "https://\u{627}\u{661}\u{64B}.example/",
            ),
            ("https://\u{E9}_.example/", "https://\u{E9}_.example/"),
            (
                "https://\u{1F600}1.example/",
                "https://\u{1F600}1.example/",
            ),
            (
                "https://\u{378}@example.com/",
                "https://\u{378}@example.com/",
            ),
            (
                "https://\u{627}1\u{661}@example.com/",
                "https://\u{627}1\u{661}@example.com/",
            ),
            (
                "https://example.com/\u{378}",
                "https://example.com/\u{378}",
            ),
            (
                "https://example.com/\u{627}1\u{661}",
                "https://example.com/\u{627}1\u{661}",
            ),
            // Userinfo, a port (empty included), a bracketed IPv6
            // host and a backslash path separator are all real
            // addresses a browser opens.
            (
                "https://user:pass@example.com:8080/a",
                "https://user:pass@example.com:8080/a",
            ),
            ("https://example.com:/a", "https://example.com:/a"),
            ("https://[::1]:8080/a", "https://[::1]:8080/a"),
            // Bracketed hosts a browser's IPv6 parser accepts:
            // the unspecified/loopback forms, a compressed and
            // a full address, upper-case hex, and an IPv4 tail.
            ("https://[::]/", "https://[::]/"),
            ("https://[2001:db8::1]/", "https://[2001:db8::1]/"),
            ("https://[0:0:0:0:0:0:0:1]/", "https://[0:0:0:0:0:0:0:1]/"),
            ("https://[FE80::ABCD]/", "https://[FE80::ABCD]/"),
            ("https://[::ffff:127.0.0.1]/", "https://[::ffff:127.0.0.1]/"),
            // Percent-encoded real host chars are the host a
            // browser opens after decoding (an ASCII letter, an
            // IDN label, the ZWNJ inside a real label, an encoded
            // label separator with a trailing dot), and encoded
            // real userinfo stays real.
            ("https://%65xample.com/", "https://%65xample.com/"),
            (
                "https://m%C3%BCnchen.example/",
                "https://m%C3%BCnchen.example/",
            ),
            (
                "https://%D9%85%DB%8C%E2%80%8C%D8%B4%D9%88%D8%AF.example/",
                "https://%D9%85%DB%8C%E2%80%8C%D8%B4%D9%88%D8%AF.example/",
            ),
            ("https://example%2Ecom./", "https://example%2Ecom./"),
            (
                "https://user%20name:pass@example.com/",
                "https://user%20name:pass@example.com/",
            ),
            // A blank-looking password under a real user name is
            // still a credential; only a blank user name names
            // nobody.
            (
                "https://user:%20@example.com/",
                "https://user:%20@example.com/",
            ),
            // Whitespace inside the userinfo is data a browser
            // percent-encodes, not a broken host: a user name or
            // password carrying a literal space (including the
            // field separator spelling, which the raw last field
            // re-joins on reload) opens exactly as shown, like
            // the encoded `%20` spellings above. Only whitespace
            // in the host/port part names no host (see the
            // rejected list).
            (
                "https://user name:pass@example.com/",
                "https://user name:pass@example.com/",
            ),
            (
                "https://user:p : ss@example.com/",
                "https://user:p : ss@example.com/",
            ),
            ("https://user: @example.com/", "https://user: @example.com/"),
            ("https://example.com\\a", "https://example.com\\a"),
            // Empty userinfo is a form browsers accept and
            // normalise (the bare `@`/`:@` drops away, `:pass@`
            // keeps its password under an empty user name), and
            // no credential is hidden or lost, so it stays
            // accepted like an empty port. Host punctuation a
            // browser's URL parser does allow (underscore,
            // braces, backtick, literal or encoded) likewise
            // stays accepted; only the forbidden set below
            // rejects.
            ("https://@example.com/", "https://@example.com/"),
            ("https://:@example.com/", "https://:@example.com/"),
            ("https://:pass@example.com/", "https://:pass@example.com/"),
            ("https://exa_mple.example/", "https://exa_mple.example/"),
            ("https://exa{mple}.example/", "https://exa{mple}.example/"),
            (
                "https://example%5Fhost.example/",
                "https://example%5Fhost.example/",
            ),
            (
                "https://example%60host.example/",
                "https://example%60host.example/",
            ),
            // A quote inside the URL is data: kept, padding aside.
            (
                "  https://example.com/?q=\"x\"  ",
                "https://example.com/?q=\"x\"",
            ),
        ] {
            UrlDraft { url: pasted.into() }.commit(&cmd).unwrap();
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::Url(ref f) if f.url == stored
                ),
                "pasted {pasted:?} should store {stored:?}"
            );
        }

        for bad in [
            "",
            "   ",
            "ftp://x",
            "example.com",
            "\"example.com\"",
            "\"\"",
            // Regression: the old bare-"http"-substring check
            // accepted every one of these — a non-web scheme or
            // protocol handler that merely mentions http, a bare
            // or schemeless spelling, an empty address after the
            // scheme, and control characters a browser strips
            // while parsing (the tab turns the shown host into
            // userinfo for the real one).
            "file:///tmp/page.html?http",
            "ms-example:open?http",
            "javascript:alert(1)//http",
            "data:text/html,http",
            "http",
            "xhttp://example.com",
            "example.com/http",
            "https://",
            // A non-empty tail is not an address: no host (only a
            // query/fragment/port), whitespace inside the host, or
            // a non-numeric / out-of-range port can never open, so
            // storing it only defers the failure to playback.
            "https://?q=1",
            "https://#frag",
            "https://:8080/path",
            "https://user@/path",
            // Whitespace in the host/port part (unlike in the
            // userinfo) names no host a browser can open, and a
            // literal-space user name is the blank user name
            // above in unencoded spelling.
            "https://exam ple.com/",
            "https://user:pass@exam ple.com/",
            "https://example.com:80 80/",
            "https:// :pass@example.com/",
            // A host (or one DNS label of it) made only of
            // blank-looking chars — the braille blank, a
            // zero-width space, a soft hyphen, a Hangul filler —
            // renders as an empty host in the field, like the
            // blank caption the window dialogs reject, and names
            // no host a browser can open: IDNA mapping drops the
            // ignorable chars and disallows the rest, leaving an
            // empty label. It used to save and only fail at
            // playback.
            "https://\u{2800}/path",
            "https://\u{200B}/",
            "https://\u{AD}/",
            "https://user@\u{3164}:8080/",
            "https://\u{2800}.example.com/",
            "https://example.\u{200B}/",
            "https://[\u{2800}]/",
            // The same blank host percent-encoded: a browser
            // percent-decodes the host before IDNA, so
            // `%E2%80%8B.example` opens as `.example` (an empty
            // label), `%20`/`%C2%A0`/`%09`/`%00` hosts are
            // invalid outright, and a malformed escape or
            // non-UTF-8 bytes name no host at all. An encoded
            // label separator splits labels like a literal dot.
            "https://%E2%80%8B.example/",
            "https://%20.example/",
            "https://%20/",
            "https://%C2%A0.example/",
            "https://%C2%AD.example/",
            "https://%E2%A0%80.example/",
            "https://example.%E2%80%8B/",
            "https://%E2%80%8B%2Eexample/",
            "https://[%E2%80%8B]/",
            "https://%09.example/",
            "https://%00.example/",
            "https://%ZZ.example/",
            "https://%+1.example/",
            "https://%FF.example/",
            // A blank-looking user name (literal or encoded)
            // names nobody while rendering as no userinfo at
            // all before the `@`, so the shown address hides
            // that credentials are being sent to the host.
            "https://\u{200B}@example.com/",
            "https://%E2%80%8B@example.com/",
            "https://%20@example.com/",
            "https://%C2%A0@example.com/",
            "https://%00@example.com/",
            "https://\u{2800}:pass@example.com/",
            // Forbidden host punctuation, literal or
            // percent-encoded: a browser's URL parser refuses
            // `< > ^ |` in a host outright, and percent-decodes
            // the host before judging it, so the encoded
            // spellings of the authority delimiters
            // (`# % / : ? @ [ \ ]`) name no host either, even
            // though they look like an ordinary named host in
            // the field. The fullwidth/small forms IDNA maps
            // onto the same punctuation fail the same way.
            // Bracketed hosts reject the same punctuation via
            // the IPv6 parser (see the bracketed cases below).
            "https://exa<mple.com/",
            "https://exa>mple.com/",
            "https://exa^mple.com/",
            "https://exa|mple.com/",
            "https://example%3Chost.com/",
            "https://example%3Ehost.com/",
            "https://example%5Ehost.com/",
            "https://example%7Chost.com/",
            "https://example%23host.com/",
            "https://example%25host.com/",
            "https://example%2Fhost.com/",
            "https://example%3Ahost.com/",
            "https://example%3Fhost.com/",
            "https://example%40host.com/",
            "https://example%5Bhost.com/",
            "https://example%5Chost.com/",
            "https://example%5Dhost.com/",
            "https://example\u{FF1C}host.com/",
            "https://example%EF%BC%9Chost.com/",
            "https://example\u{FE64}host.com/",
            "https://[exa<mple]/",
            "https://[exa%3Emple]/",
            // A bracketed host is not a name in brackets: a
            // browser hands it straight to its IPv6 parser (no
            // percent-decoding first, zone identifiers
            // intentionally unsupported, no IPvFuture), so a
            // bracketed domain/IPv4 address, a malformed or
            // out-of-range IPv6 address, a zone id, an
            // IPvFuture literal and a percent-encoded IPv6
            // spelling all fail there. They used to save here
            // and only fail at playback.
            "https://[example.com]/",
            "https://[hello]/",
            "https://user@[hello]:8080/",
            "https://[127.0.0.1]/",
            "https://[999.999.999.999]/",
            "https://[999.1.1.1]/",
            "https://[]/",
            "https://[::ffff:999.1.1.1]/",
            "https://[::ffff:127.0.0.01]/",
            "https://[::ffff:127.1]/",
            "https://[fe80::1%25eth0]/",
            "https://[fe80::1%eth0]/",
            "https://[v1.fe80::a+en1]/",
            "https://[::1::2]/",
            "https://[12345::]/",
            "https://[g::1]/",
            "https://[1:2:3:4:5:6:7:8:9]/",
            "https://[1:2:3:4:5:6:7]/",
            "https://[:]/",
            "https://[%3A%3A1]/",
            "https://[::%31]/",
            "https://exa mple.com/path",
            "https://example.com:abc/path",
            "https://example.com:99999/path",
            "https://good.example\t@evil.example",
            "https://example.com/\0evil",
            // IDNA-disallowed or IDNA-ignored chars inside a real
            // label: a browser rejects the bidi controls/marks,
            // private-use chars, U+FFFD, interlinear/object
            // specials and tag chars outright, and silently
            // strips the ignored format chars (soft hyphen,
            // zero-width space, BOM, grapheme joiner, word
            // joiner, Hangul/Khmer/Mongolian fillers, variation
            // selectors, musical/shorthand format controls), so
            // `ex<soft hyphen>ample.com` saved here opened
            // `example.com` — a different host than the one
            // typed — and the disallowed spellings only failed
            // at playback. The percent-encoded spellings decode
            // to the same chars and reject the same way.
            "https://ex\u{202E}ample.com/",
            "https://\u{202A}example.com/",
            "https://ex\u{2066}ample.com/",
            "https://ex\u{61C}ample.com/",
            "https://ex\u{200E}ample.com/",
            "https://ex\u{E000}ample.com/",
            "https://ex\u{F0000}ample.com/",
            "https://ex\u{FFFD}ample.com/",
            "https://ex\u{FFFC}ample.com/",
            "https://ex\u{E0020}ample.com/",
            "https://ex\u{AD}ample.com/",
            "https://ex\u{200B}ample.com/",
            "https://ex\u{FEFF}ample.com/",
            "https://ex\u{34F}ample.com/",
            "https://ex\u{2060}ample.com/",
            "https://ex\u{3164}ample.com/",
            "https://ex\u{115F}ample.com/",
            "https://ex\u{17B4}ample.com/",
            "https://ex\u{180E}ample.com/",
            "https://ex\u{180B}ample.com/",
            "https://ex\u{FE0F}ample.com/",
            "https://ex\u{E0100}ample.com/",
            "https://ex\u{1D173}ample.com/",
            "https://ex%E2%80%AEample.com/",
            "https://ex%EE%80%80ample.com/",
            "https://ex%C2%ADample.com/",
            // Joiners outside the contexts IDNA allows them
            // (between Latin/CJK letters, at a label edge, in
            // an emoji sequence) reject in a browser; the
            // Persian/Indic/Syriac spellings above stay valid.
            "https://ex\u{200C}ample.com/",
            "https://ex\u{200D}ample.com/",
            "https://\u{4E2D}\u{200C}\u{6587}.example/",
            "https://\u{645}\u{200C}.example/",
            "https://\u{200C}\u{645}.example/",
            // Fullwidth ASCII variants: UTS46 compatibility
            // mapping rewrites every fullwidth letter, digit,
            // hyphen, underscore and punctuation mark onto its
            // ASCII counterpart before IDNA, so the saved
            // spelling is not the host that opens (a fullwidth
            // "example" opens example.com, a fullwidth
            // digit/hyphen/underscore likewise, and even a
            // fullwidth "!" opens as "!"). The percent-encoded
            // spelling decodes to the same chars. Only the
            // fullwidth dot stays accepted, as a label
            // separator (see the accepted list).
            "https://\u{FF45}\u{FF58}\u{FF41}\u{FF4D}\u{FF50}\u{FF4C}\u{FF45}.com/",
            "https://ex\u{FF41}mple.com/",
            "https://example\u{FF11}.com/",
            "https://exam\u{FF0D}ple.com/",
            "https://ex\u{FF3F}ample.com/",
            "https://ex\u{FF01}ample.com/",
            "https://\u{FF25}XAMPLE.com/",
            "https://%EF%BD%85xample.com/",
            // The other compatibility-mapped host forms: UTS46
            // mapping rewrites each of these onto a different
            // host before IDNA (circled/parenthesised letters
            // and digits, super/subscripts, roman numerals,
            // ligatures, the Kelvin sign, long s, halfwidth
            // katakana/hangul, micro/ohm/angstrom signs, squared
            // and CJK-compatibility forms, vulgar fractions,
            // ordinal indicators, modifier letters, unit/numero/
            // telephone symbols), so the saved spelling is not
            // the host that opens; a few (the small full stop,
            // presentation forms) a browser refuses outright.
            // The percent-encoded spelling decodes to the same
            // chars. Only the label separators above stay.
            "https://ex\u{24D0}ample.com/",
            "https://ex\u{2460}ample.com/",
            "https://ex\u{249C}ample.com/",
            "https://ex\u{B2}ample.com/",
            "https://ex\u{207F}ample.com/",
            "https://ex\u{2082}ample.com/",
            "https://ex\u{2167}ample.com/",
            "https://ex\u{FB00}ample.com/",
            "https://ex\u{132}ample.com/",
            "https://ex\u{212A}ample.com/",
            "https://ex\u{17F}ample.com/",
            "https://ex\u{FF76}ample.com/",
            "https://ex\u{FF65}ample.com/",
            "https://ex\u{FFA1}ample.com/",
            "https://ex\u{B5}ample.com/",
            "https://ex\u{2126}ample.com/",
            "https://ex\u{212B}ample.com/",
            "https://ex\u{3300}ample.com/",
            "https://ex\u{F900}ample.com/",
            "https://ex\u{BD}ample.com/",
            "https://ex\u{AA}ample.com/",
            "https://ex\u{1D43}ample.com/",
            "https://ex\u{33A1}ample.com/",
            "https://ex\u{2116}ample.com/",
            "https://ex\u{2121}ample.com/",
            "https://ex\u{203C}ample.com/",
            "https://ex\u{FE50}ample.com/",
            "https://ex\u{FE52}ample.com/",
            "https://ex\u{FB2E}ample.com/",
            "https://ex%E2%92%90ample.com/",
            "https://ex%EF%BD%B6ample.com/",
            // Casefold-only UTS46 mappings NFKC leaves stable:
            // Greek letters with ypogegrammeni/prosgegrammeni
            // (small and capital) expand to the vowel plus iota
            // (ᾳ and ᾼ both open αι, ᾀ/ᾈ open ἀι), the combining
            // ypogegrammeni U+0345 becomes a full iota, and the
            // Cyrillic small letters U+1C80..=U+1C88 map onto
            // the ordinary letters (ᲀ opens в, ᲈ opens ꙋ) — so
            // the saved spelling is not the host that opens,
            // exactly as with the compatibility forms above.
            // The percent-encoded spellings decode to the same
            // chars. Pure case folding (the Cherokee pair and
            // the upper-case IDN label in the accepted list)
            // stays accepted.
            "https://\u{1FB3}.example/",
            "https://\u{1F80}.example/",
            "https://\u{1F88}.example/",
            "https://\u{1FBC}.example/",
            "https://a\u{345}.example/",
            "https://\u{345}.example/",
            "https://\u{1C80}.example/",
            "https://\u{1C88}.example/",
            "https://%E1%BE%B3.example/",
            "https://%E1%B2%80.example/",
            // A label starting with a combining mark (general
            // category Mn/Mc/Me) has no base character: IDNA
            // refuses it outright, so a browser rejects the
            // whole address at playback. It used to save here —
            // in the first label or a later one, after any IDNA
            // label separator, and in its percent-encoded
            // spelling, which decodes to the same mark. The
            // same marks after a base (accepted list above) are
            // real IDN spelling and stay.
            "https://\u{301}.example/",
            "https://example.\u{301}com/",
            "https://\u{93E}.example/",
            "https://\u{20DD}.example/",
            "https://\u{5B0}.example/",
            "https://\u{E31}.example/",
            "https://example\u{3002}\u{301}com/",
            "https://example\u{FF61}\u{301}com/",
            "https://%CC%81.example/",
            "https://example%2E%CC%81com/",
            // An unassigned code point (general category Cn:
            // U+0378, U+0530, U+2FE0) names no character IDNA
            // can map, so a browser rejects the whole address
            // at playback — in any label, and in its
            // percent-encoded spelling, which decodes to the
            // same code point. Assigned symbols (the snowman
            // and copyright sign in the accepted list) open as
            // shown and stay.
            "https://ex\u{378}ample.example/",
            "https://example.ex\u{530}ample/",
            "https://ex\u{2FE0}ample.example/",
            "https://ex%CD%B8ample.example/",
            // The IDNA bidi rule: a label carrying a
            // right-to-left letter or an Arabic-Indic digit
            // (AN) must start with the RTL letter, may not mix
            // European digits (EN, including the extended
            // Arabic-Indic digits U+06F0..) with AN in one
            // label, may not carry a left-to-right letter, and
            // must end with an RTL letter, a digit or a mark —
            // not a neutral/terminator/separator. A browser
            // rejects every one of these at playback; the
            // percent-encoded spelling decodes to the same
            // label. Each digit kind alone after an RTL letter
            // (accepted list) is real spelling and stays.
            "https://\u{627}1\u{661}.example/",
            "https://\u{627}\u{661}1.example/",
            "https://\u{5D0}1\u{661}.example/",
            "https://\u{627}\u{661}\u{6F1}.example/",
            "https://example.\u{627}1\u{661}/",
            "https://%D8%A71%D9%A1.example/",
            "https://\u{661}\u{662}.example/",
            "https://a\u{661}.example/",
            "https://\u{661}a.example/",
            "https://\u{1F600}\u{661}.example/",
            "https://1\u{5D0}.example/",
            "https://a\u{5D0}.example/",
            "https://\u{5D0}a.example/",
            "https://_\u{5D0}.example/",
            "https://\u{1F600}\u{5D0}.example/",
            "https://\u{5D0}_.example/",
            "https://\u{627}$.example/",
            "https://\u{627}-.example/",
            "https://\u{627},.example/",
            "https://\u{5D0}\u{1F600}.example/",
            // Quote spellings the paste cleanup does not unwrap
            // (single quotes, a wrapping pair around a URL that
            // itself contains quotes) are not the address itself:
            // stored verbatim they would not launch as the shown
            // URL, so they reject like any non-address.
            "'https://example.com'",
            "\"https://example.com/?q=\"x\"\"",
        ] {
            assert_eq!(
                UrlDraft { url: bad.into() }.commit(&cmd),
                Err(DialogReject::MessageFocused {
                    text: INVALID_URL_MESSAGE,
                    focus: "url",
                }),
                "url {bad:?} should be rejected"
            );
        }
        // Case-sensitive scheme match, as before.
        assert_eq!(
            UrlDraft {
                url: "HTTP://x".into()
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_URL_MESSAGE,
                focus: "url",
            })
        );
    }

    #[test]
    fn url_untouched_stored_playback_target_survives_ok() {
        // Regression: playback dispatches a stored handler
        // scheme, local path, environment spelling or upper-case
        // scheme verbatim (and this dialog's Test launch opens
        // the same targets), but an untouched OK rejected every
        // one of them as not-a-web-address, trapping the user
        // into rewriting a working target or cancelling. The
        // untouched stored value now survives OK verbatim; the
        // same text typed over a different stored value still
        // rejects, as do blank and control-carrying stored
        // targets. A separator-carrying stored target survives:
        // the loader re-joins this raw last field's tail.
        for stored in [
            "mailto:someone@example.com",
            "~/page.html",
            "%SITE_URL%",
            "$SITE_URL",
            "HTTP://example.com",
            "ftp://example.com/file",
            "mailto:a : b@example.com",
            // Padded/quoted spellings playback unwraps stay
            // verbatim, like the other path dialogs.
            "  \"mailto:someone@example.com\"  ",
        ] {
            let cmd = shared(UrlCommand {
                url: stored.into(),
            });
            let draft = UrlDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            draft.commit(&cmd).unwrap();
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::Url(ref f) if f.url == stored
                ),
                "untouched stored {stored:?} must survive OK verbatim"
            );
        }

        // Typed over a different stored value, the same targets
        // are still not the web address this dialog asks for.
        let cmd = shared(UrlCommand {
            url: "https://stored.example".into(),
        });
        for typed in ["mailto:someone@example.com", "~/page.html", "%SITE_URL%"] {
            assert_eq!(
                UrlDraft { url: typed.into() }.commit(&cmd),
                Err(DialogReject::MessageFocused {
                    text: INVALID_URL_MESSAGE,
                    focus: "url",
                }),
                "typed {typed:?} must still be rejected"
            );
        }

        // Untouched stored targets playback itself refuses (or
        // the file cannot represent) still reject instead of
        // being preserved into a failing command.
        for stored in [
            "",
            "   ",
            "https://good.example\t@evil.example",
            "mailto:someone@example.com\u{1}",
        ] {
            let cmd = shared(UrlCommand {
                url: stored.into(),
            });
            let draft = UrlDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert!(
                draft.commit(&cmd).is_err(),
                "untouched stored {stored:?} must still be rejected"
            );
        }
    }

    #[test]
    fn url_test_launch_uses_draft_text_without_saving() {
        let cmd = shared(UrlCommand {
            url: "https://stored.example".into(),
        });
        let host = MockHost::new();
        let hooks = EditDialogHooks::default();
        // C# btnTest_Click: blank-check only, Process.Start(raw text) —
        // no SaveCommand, no http validation, command untouched.
        UrlDraft {
            url: "not a url".into(),
        }
        .test_launch(&cmd, &host, &hooks);
        let calls = host.calls_named("open_url");
        assert_eq!(calls.len(), 1);
        assert!(calls[0].args.contains("not a url"));

        UrlDraft {
            url: "http://new.example".into(),
        }
        .test_launch(&cmd, &host, &hooks);
        let calls = host.calls_named("open_url");
        assert_eq!(calls.len(), 2);
        assert!(calls[1].args.contains("new.example"));

        // Blank draft launches nothing.
        UrlDraft { url: "   ".into() }.test_launch(&cmd, &host, &hooks);
        assert_eq!(host.calls_named("open_url").len(), 2);

        // A quoted/padded paste launches the clean URL, matching
        // what Save stores; a quoted-empty draft is blank.
        UrlDraft {
            url: "  \"https://quoted.example\"  ".into(),
        }
        .test_launch(&cmd, &host, &hooks);
        let calls = host.calls_named("open_url");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].args, "(\"https://quoted.example\")");
        UrlDraft { url: "\"\"".into() }.test_launch(&cmd, &host, &hooks);
        assert_eq!(host.calls_named("open_url").len(), 3);

        // A target carrying control characters launches nothing:
        // the shell/browser would open a different address than
        // the one shown (NUL truncation, tab-stripping).
        for bad in [
            "https://example.com/\0evil",
            "https://good.example\t@evil.example",
        ] {
            assert!(
                UrlDraft { url: bad.into() }
                    .test_launch(&cmd, &host, &hooks)
                    .is_none(),
                "{bad:?} should not launch"
            );
        }
        assert_eq!(host.calls_named("open_url").len(), 3);

        // The command was never mutated by Test launch.
        let stored_url = {
            let guard = lock_command(&cmd).unwrap();
            match guard.edit_dialog_fields() {
                Some(EditDialogFields::Url(f)) => f.url.clone(),
                other => panic!("unexpected fields: {other:?}"),
            }
        };
        assert_eq!(stored_url, "https://stored.example");
    }

    #[test]
    fn url_test_launch_never_launches_line_break_mangled_form() {
        // OK rejects a freshly entered line break (the single-line
        // field would store `\n` as a space and strip a lone `\r`,
        // opening a different address), but Test launch bypassed
        // that check and launched the mangled spelling anyway. A
        // break in the draft must refuse with a message instead,
        // and an untouched stored target carrying one must be
        // judged verbatim — refused for a web address, launched
        // exactly for a schemeless local target, as playback does.
        let reported = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = reported.clone();
        let hooks = EditDialogHooks {
            notify: Some(std::rc::Rc::new(move |req| {
                sink.borrow_mut().push(req.text);
            })),
            ..Default::default()
        };
        let host = MockHost::new();
        let cmd = shared(UrlCommand {
            url: "https://stored.example/".into(),
        });
        for bad in [
            "https://example.com/a\nb",
            "https://example.com/a\rb",
            "https://exa\nmple.com/",
        ] {
            assert!(
                UrlDraft { url: bad.into() }
                    .test_launch(&cmd, &host, &hooks)
                    .is_none(),
                "{bad:?} should not launch"
            );
        }
        assert_eq!(host.calls_named("open_url").len(), 0);
        assert_eq!(reported.borrow().len(), 3);
        assert!(
            reported.borrow().iter().all(|t| t.contains("line break")),
            "{:?}",
            reported.borrow()
        );

        // Untouched stored web address with a break: the form hands
        // the LF back as a space, but Test must not open that
        // mangled address — playback refuses the stored spelling.
        let cmd = shared(UrlCommand {
            url: "https://example.com/a\nb".into(),
        });
        assert!(UrlDraft {
            url: "https://example.com/a b".into(),
        }
        .test_launch(&cmd, &host, &hooks)
        .is_none());
        assert_eq!(host.calls_named("open_url").len(), 0);

        // Untouched stored schemeless target with a break launches
        // verbatim, not the field's space-mangled spelling.
        let cmd = shared(UrlCommand {
            url: "/tmp/report\nfinal.html".into(),
        });
        assert!(UrlDraft {
            url: "/tmp/report final.html".into(),
        }
        .test_launch(&cmd, &host, &hooks)
        .is_some());
        let calls = host.calls_named("open_url");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].args, format!("({:?})", "/tmp/report\nfinal.html"));

        // The pasted-CRLF artefact still collapses to the one space,
        // matching what OK stores.
        let cmd = shared(UrlCommand {
            url: "https://stored.example/".into(),
        });
        assert!(UrlDraft {
            url: "https://example.com/a\r b".into(),
        }
        .test_launch(&cmd, &host, &hooks)
        .is_some());
        let calls = host.calls_named("open_url");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].args, format!("({:?})", "https://example.com/a b"));
    }

    #[test]
    fn url_test_launch_failure_is_reported_not_silent() {
        // Help/About/license audit: `Process.Start(url)` throws when
        // no handler/browser exists; the unchecked `open_url` path
        // discarded that failure, so Test launch (like the Help /
        // purchase links) silently did nothing. The failure must
        // surface through the dialog's notify hook, naming the URL.
        let cmd = shared(UrlCommand {
            url: "https://stored.example".into(),
        });
        let mut host = MockHost::new();
        host.open_url_checked_result = Some(Err("no handler".into()));
        let reported = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = reported.clone();
        let hooks = EditDialogHooks {
            notify: Some(std::rc::Rc::new(move |req| {
                sink.borrow_mut().push(req.text);
            })),
            ..Default::default()
        };
        UrlDraft {
            url: "https://example.com".into(),
        }
        .test_launch(&cmd, &host, &hooks);
        let reported = reported.borrow();
        assert_eq!(reported.len(), 1, "launch failure must be reported");
        assert!(reported[0].contains("https://example.com"), "{reported:?}");
        assert!(reported[0].contains("no handler"), "{reported:?}");
    }

    // -- wrong-command guards -------------------------------------------------

    #[test]
    fn drafts_reject_wrong_command_variant() {
        let cmd = shared(CommentCommand { text: "t".into() });
        assert_eq!(
            LabelDraft {
                label_name: "x".into()
            }
            .commit(&cmd),
            Err(DialogReject::WrongCommand)
        );
        assert_eq!(
            RepeatDraft {
                repeat_mode: 0,
                repeat_count: 1,
                ..Default::default()
            }
            .commit(&cmd),
            Err(DialogReject::WrongCommand)
        );
        assert!(GotoDraft::load(&*lock_command(&cmd).unwrap()).is_none());
        assert!(CSharpDraft::load(&*lock_command(&cmd).unwrap()).is_none());
    }

    // -- sorted_combo_values ----------------------------------------------------

    #[test]
    fn sorted_combo_values_case_insensitive() {
        assert_eq!(
            sorted_combo_values(vec!["b".into(), "A".into(), "a".into(), "C".into()]),
            vec!["A", "a", "b", "C"]
        );
    }

    // -- rasphone.pbk INI section enumeration (IniHelper.EnumSections) ----

    #[test]
    fn ras_pbk_absolute_env_dir_ignores_relative_home() {
        use std::ffi::OsString;
        assert_eq!(
            ras_pbk::absolute_env_dir(Some(OsString::from("/home/tester"))),
            Some(std::path::PathBuf::from("/home/tester"))
        );
        // Relative/empty HOME counts as missing, never a
        // cwd-relative pbk probe.
        for rel in ["home/tester", ".", ""] {
            assert_eq!(
                ras_pbk::absolute_env_dir(Some(OsString::from(rel))),
                None,
                "{rel:?}"
            );
        }
        assert_eq!(ras_pbk::absolute_env_dir(None), None);
    }

    #[test]
    fn ras_pbk_enum_sections_basic() {
        let text = "[VPN One]\r\nPhoneNumber=5551234\r\n\r\n[Office-Dialup]\r\nDEVICE=modem\r\n";
        assert_eq!(
            ras_pbk::enum_sections(text),
            vec!["VPN One".to_string(), "Office-Dialup".to_string()]
        );
        // LF-only and mixed endings parse identically.
        assert_eq!(
            ras_pbk::enum_sections("[A]\nx=1\n[B]\ny=2"),
            vec!["A".to_string(), "B".to_string()]
        );
    }

    #[test]
    fn ras_pbk_enum_sections_ignores_comments_keys_blanks() {
        let text = "; leading comment\n# hash comment\nPhoneNumber=1\n\n   \n[Real]\n; inner comment\n# inner\nkey = value\n[Other] ; trailing note\n";
        assert_eq!(
            ras_pbk::enum_sections(text),
            vec!["Real".to_string(), "Other".to_string()]
        );
    }

    #[test]
    fn ras_pbk_enum_sections_whitespace_and_trimming() {
        // Whitespace before `[` and around the name is ignored; text
        // after `]` does not leak into the name.
        let text = "   [  Spaced Name  ]   extra\n\t[TAB]\t\n";
        assert_eq!(
            ras_pbk::enum_sections(text),
            vec!["Spaced Name".to_string(), "TAB".to_string()]
        );
        // `[]` and whitespace-only names carry no section.
        assert!(ras_pbk::enum_sections("[]\n[   ]\n[Ok]\n").eq(&["Ok".to_string()]));
    }

    #[test]
    fn ras_pbk_enum_sections_case_insensitive_dedup() {
        // Windows merges duplicate sections case-insensitively; the
        // first spelling wins and file order is kept.
        let text = "[VPN]\n[B]\n[vpn]\nkey=1\n";
        assert_eq!(
            ras_pbk::enum_sections(text),
            vec!["VPN".to_string(), "B".to_string()]
        );
    }

    #[test]
    fn ras_pbk_enum_sections_unclosed_bracket() {
        // No `]` on the line: the name runs to end-of-line (lenient,
        // matching the Windows parser's tolerance).
        assert_eq!(
            ras_pbk::enum_sections("[Unclosed\n[Closed]\n"),
            vec!["Unclosed".to_string(), "Closed".to_string()]
        );
    }

    #[test]
    fn ras_pbk_decode_profile_utf16() {
        // UTF-16LE with BOM — the W profile API accepts Unicode files.
        let mut bytes = vec![0xFF, 0xFE];
        for u in "[VPN]\nkey=1".encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            ras_pbk::enum_sections(&ras_pbk::decode_profile(&bytes)),
            vec!["VPN".to_string()]
        );
        // UTF-16BE with BOM.
        let mut bytes = vec![0xFE, 0xFF];
        for u in "[BE]".encode_utf16() {
            bytes.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(
            ras_pbk::enum_sections(&ras_pbk::decode_profile(&bytes)),
            vec!["BE".to_string()]
        );
        // Plain ANSI/UTF-8 bytes pass through.
        assert_eq!(ras_pbk::decode_profile(b"[A]\n"), "[A]\n");
    }

    #[test]
    fn ras_nmcli_list_keeps_only_vpn_types_and_unescapes() {
        // `nmcli -t -f NAME,TYPE connection show` terse output:
        // `:`/`\` inside a name are backslash-escaped.
        let out = "Wired connection 1:802-3-ethernet\n\
                   Office VPN:vpn\n\
                   Home WG:wireguard\n\
                   Weird\\: Name:vpn\n\
                   Back\\\\slash:vpn\n\
                   DSL Dial-up:pppoe\n\
                   Mobile Broadband:gsm\n\
                   lo:loopback\n";
        assert_eq!(
            parse_nmcli_connections(out),
            vec![
                "Office VPN".to_string(),
                "Home WG".to_string(),
                "Weird: Name".to_string(),
                "Back\\slash".to_string(),
                "DSL Dial-up".to_string(),
                "Mobile Broadband".to_string(),
            ]
        );
        assert!(parse_nmcli_connections("").is_empty());
    }

    #[test]
    fn ras_scutil_list_extracts_quoted_names() {
        let out = "Available network connection services in the current set (*=enabled):\n\
                   * (Disconnected)   11111111-2222-3333-4444-555555555555   VPN (com.apple.ppp.l2tp) \"Office VPN\" [VPN:com.apple.ppp.l2tp]\n\
                   * (Connected)      66666666-7777-8888-9999-000000000000   PPP (com.apple.ppp.pppoe) \"Dial-Up\" [PPP:com.apple.ppp.pppoe]\n";
        assert_eq!(
            parse_scutil_connections(out),
            vec!["Office VPN".to_string(), "Dial-Up".to_string()]
        );
        assert!(parse_scutil_connections("").is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ras_capture_tool_drains_large_output() {
        // Regression: stdout was read only after exit, so a listing
        // larger than the pipe buffer deadlocked until the 3 s
        // timeout and the RAS combo came up empty.
        let out = capture_tool(&[
            "/bin/sh",
            "-c",
            "i=0; while [ $i -lt 4000 ]; do \
             echo 'Office VPN:vpn-xxxxxxxxxxxxxxxxxxxxxxxx'; i=$((i+1)); done",
        ])
        .expect("large listing captured");
        assert_eq!(out.lines().count(), 4000);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ras_capture_tool_does_not_wait_for_grandchild_stdout() {
        // Regression: collecting the listing by joining the reader
        // thread waits for pipe EOF, which a grandchild that
        // inherited stdout delays long after the tool exited —
        // opening the dialog hung past the 3 s timeout. The
        // listing that already arrived must come back promptly.
        let started = std::time::Instant::now();
        let out = capture_tool(&["/bin/sh", "-c", "sleep 10 & echo 'Office VPN:vpn'; exit 0"])
            .expect("listing captured");
        assert_eq!(out.trim(), "Office VPN:vpn");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "waited on grandchild stdout: {:?}",
            started.elapsed()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ras_capture_tool_caps_retained_output() {
        // Regression: the drain thread retained every byte the
        // tool printed, so a misbehaving/wrapper tool spewing
        // stdout could grow the buffer without bound (gigabytes
        // inside the 3 s timeout, or forever via a grandchild
        // that inherited stdout) and OOM the app while the RAS
        // dialog enumerates connections. Retention is capped at
        // 256 KiB — far more than any real connection list —
        // while draining continues so the tool never blocks on
        // a full pipe, and a truncated final line is dropped
        // rather than parsed as a bogus connection.
        let started = std::time::Instant::now();
        let out = capture_tool(&[
            "/bin/sh",
            "-c",
            "echo 'Office VPN:vpn'; \
             head -c 1048576 /dev/zero | tr '\\0' 'x'",
        ])
        .expect("listing captured");
        assert!(
            out.len() <= 256 * 1024,
            "retained {} bytes, over the cap",
            out.len()
        );
        assert_eq!(out, "Office VPN:vpn\n");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "spewing tool blocked or timed out: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn ras_connection_names_dedup_across_sources() {
        // The same connection in both phonebook files, twice in
        // the native listing, or in both sources is offered once,
        // first spelling wins.
        assert_eq!(
            dedup_connection_names(vec![
                "Office VPN".into(),
                "office vpn".into(),
                "Home WG".into(),
                "Home WG".into(),
            ]),
            vec!["Office VPN".to_string(), "Home WG".to_string()]
        );
        assert!(dedup_connection_names(Vec::new()).is_empty());
    }

    #[test]
    fn ras_pbk_missing_file_is_empty() {
        assert!(ras_pbk::enum_sections_file(std::path::Path::new(
            "/nonexistent/definitely/missing/rasphone.pbk"
        ))
        .is_empty());
        // End-to-end: no pbk at the resolved locations on a clean
        // machine -> empty (locations may exist on dev boxes; only
        // assert the function doesn't panic and returns strings).
        let _ = ras_phonebook_connections();
    }

    #[test]
    fn ras_pbk_oversized_file_reads_bounded_prefix() {
        // A huge/corrupt phonebook (sync/backup mishap, stuffed
        // file) must not be loaded whole when EditRasForm opens:
        // sections inside the retained prefix still list, a
        // section past the cap does not, and the partial final
        // line at the cut is dropped rather than parsed as a
        // truncated connection name.
        let dir = csharp_size_test_dir("ras-pbk-oversized");
        let path = dir.join("rasphone.pbk");
        let mut body = String::from("[Early]\nPhoneNumber=1\n");
        // Pad past any sane phonebook cap with comment lines,
        // then a section that only an unbounded read would see.
        while body.len() <= 4 * 1024 * 1024 {
            body.push_str("; padding padding padding padding\n");
        }
        body.push_str("[Late]\nPhoneNumber=2\n");
        std::fs::write(&path, body).unwrap();
        assert_eq!(
            ras_pbk::enum_sections_file(&path),
            vec!["Early".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ras_pbk_fifo_is_empty_without_blocking() {
        // A FIFO (or device/socket) squatting on the phonebook
        // path reads as missing/unreadable at once instead of
        // blocking the dialog open on a writer that never comes.
        let dir = csharp_size_test_dir("ras-pbk-fifo");
        let path = dir.join("rasphone.pbk");
        if std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(ras_pbk::enum_sections_file(&path).is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finished_session_blocks_queued_callbacks_but_retries_stay_live() {
        crate::ui_test_harness::run_on_ui_thread(
            finished_session_blocks_queued_callbacks_but_retries_stay_live_body,
        );
    }

    fn finished_session_blocks_queued_callbacks_but_retries_stay_live_body() {
        // The guard every OK/aux callback checks first: live until
        // the first close claims the session, finished ever after —
        // so a queued OK (or IF Test, which also saves the draft)
        // after Cancel cannot re-apply the draft and a queued
        // second OK cannot re-commit.
        let form = EditCommentForm::new().unwrap();
        let weak = form.as_weak();
        let closed = Rc::new(Cell::new(0));
        let closed2 = closed.clone();
        let session = new_session(move |_| closed2.set(closed2.get() + 1));
        assert!(!session_finished(&session));
        // A validation-rejected OK never calls `finish_dialog`, and
        // a close cancelled by the armed prevent-close latch does
        // not finish the session either: both stay live for retry.
        session.borrow().prevent_form_close.set(true);
        assert!(!finish_dialog(&weak, &session, DialogOutcome::Cancelled));
        assert!(!session_finished(&session));
        assert_eq!(closed.get(), 0);
        // The retry closes for real, exactly once.
        assert!(finish_dialog(&weak, &session, DialogOutcome::Cancelled));
        assert!(session_finished(&session));
        assert_eq!(closed.get(), 1);
        assert!(finish_dialog(&weak, &session, DialogOutcome::Confirmed));
        assert_eq!(closed.get(), 1);
    }

    /// Source pin (the callbacks need a live window): all thirteen
    /// batch-4 OK handlers check `session_finished` before
    /// `mark_dirty`/draft commit, and the auxiliary callbacks with
    /// effects outside the form (IF Test/Help, browse, URL Test,
    /// caption min/max) check it too. The code editor's Cancel/X
    /// also persist the form size before `finish_dialog`, so they
    /// are guarded as well; the other Cancel/X paths only call
    /// `finish_dialog`, which is already single-shot.
    #[test]
    fn batch4_close_paths_are_single_shot() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialogs_edit4.rs"),
        )
        .unwrap();
        // Production code only (the tests register dummy callbacks).
        // Split on the test module, not the first `#[cfg(test)]`:
        // a test-only helper above the production code would
        // otherwise truncate the pin to the file header.
        let src = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        // 13 OK + 3 Test + 3 Help + browse + URL Test + min + max
        // + code-editor Cancel + X = 25 guarded sites.
        assert_eq!(
            src.matches("if session_finished(&session) {").count(),
            25,
            "every batch-4 OK/aux callback must guard on session_finished"
        );
        // Each OK guard precedes its mark_dirty call. The code
        // editor registers `on_ok`, the other twelve `on_ok_pressed`.
        let mut ok_chunks: Vec<&str> = src.split("form.on_ok_pressed").skip(1).collect();
        ok_chunks.extend(src.split("form.on_ok(").skip(1));
        assert_eq!(ok_chunks.len(), 13, "thirteen batch-4 OK handlers");
        for chunk in ok_chunks {
            let guard = chunk.find("session_finished").expect("OK guard");
            let dirty = chunk.find("mark_dirty").expect("OK mark_dirty");
            assert!(guard < dirty, "OK guard must run before mark_dirty/commit");
        }
    }
}
