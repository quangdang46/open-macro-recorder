//! Glue for the batch-2 edit dialogs — file, window and clipboard
//! commands — ports of `EditForms/{EditFileOpenForm,EditCopyFileForm,
//! EditDelFileForm,EditIfFileExistsForm,EditCloseWindowForm,
//! EditSwitchToWindowForm,EditMoveWndForm,EditIfWindowExistsForm,
//! EditIfWndInFocusForm,EditIfProcessForm,EditSetClipForm,
//! EditIncrClipForm,EditTypeTextForm,EditTypeDateForm,
//! EditTypeEnvirForm}.cs`.
//!
//! Structure mirrors `dialogs_edit1.rs`/`dialogs_edit3.rs`: plain-Rust
//! `*Draft` structs mapping 1:1 onto the `.slint` in-out properties,
//! `load`/`apply` against `&dyn MacroCommand` via the
//! `edit_dialog_fields`/`apply_edit_dialog_fields` accessors (no
//! downcasting), `commit` write-back through the command mutex, and
//! `from_form`/`apply_to_form` Slint wrappers. Window/process dropdown
//! contents reuse [`window_titles_for_dialog`]/[`process_names_for_dialog`]
//! from `dialogs_edit1`.
//!
//! spec-faithful quirks preserved:
//! - Every `SaveCommand` stores the control text VERBATIM (no trim;
//!   single-line fields strip a pasted CR — `single_line_text` in
//!   `dialogs_edit1` — so save/reload can't split the `.mcr` line);
//!   only the emptiness check trims. Path fields are the exception:
//!   a quoted "copy as path" spelling or stray surrounding spaces
//!   strip via `path_field_text`, since the verbatim spelling only
//!   ever missed at playback. Exceptions: SET CLIPBOARD stores
//!   `Text.Trim()`/`PromptText.Trim()` and TYPE DATE stores
//!   `FormatString.Trim()`. A field left untouched keeps its
//!   stored value verbatim, though: the single-line field cannot
//!   hold a stored CR/LF (or a padded/quoted path spelling), and
//!   OK must not overwrite it with the mangled/healed spelling
//!   when only another field changed (`preserved_*_field` in
//!   `dialogs_edit1`).
//! - `EditFileOpenForm` writes `Arguments = null` when the parameters
//!   box trims to empty — stored here as `""` (the .mcr field is empty
//!   either way).
//! - `EditSetClipForm` assigns `Text`, then `PromptForValue` (whose
//!   setter CLEARS `Text` when enabling), then `PromptText` — the
//!   engine accessor reproduces that order, so enabling the prompt
//!   radio discards typed clipboard text exactly like the specified.
//! - `EditMoveWndForm` radios map onto the stored (swapped)
//!   `MoveWindowCommand.state`: Maximize->2, Minimize->1, Normal->0 —
//!   NOT the file `StateCode`.
//! - `EditTypeEnvirForm_Load` never writes `VarName` back into the
//!   combo — the specified dialog always opens with an empty field; mirrored
//!   by [`TypeEnvirDraft::load`]. The stored name is verbatim, except
//!   that a spelling which names nothing here while its trimmed /
//!   `%NAME%`-unwrapped / case-folded form names a defined variable
//!   stores that defined spelling instead (the path-field rule: the
//!   verbatim spelling only ever missed at playback, while a literal
//!   defined spelling — padded included — always wins), and names
//!   no environment can hold (`=` or NUL anywhere, or a line break
//!   the line-based file cannot store) are refused up front.
//! - The four window-title dialogs (CLOSE/SWITCH/IF WINDOW EXISTS/IF
//!   WINDOW IN FOCUS) share one field payload; the process dialog has
//!   its own because `to_line` drops the regex flag (C# quirk).
//! - `btnTest` (`BaseEditIfForm`) runs `SaveCommand()` then
//!   `EvaluateCondition()`; a failed save leaves the command unchanged
//!   and the OLD values are still evaluated — mirrored by the `test_*`
//!   helpers, which commit best-effort then evaluate the effective
//!   fields. `EditFileOpenForm`'s "Test launch" likewise runs
//!   `SaveCommand()` then `ProcessCommand()` regardless of validation.
//!
//! internal notes:
//! - `MessageBox.Show` texts are returned via [`DialogReject::Message`]
//!   / reported through [`EditDialogHooks::notify`]; the shell owns the
//!   actual popup (same split as `dialogs_edit1`).
//! - NumericUpDown fields can't hold invalid text in C#; free text that
//!   doesn't parse is rejected with [`DialogReject::InvalidNumber`] and
//!   valid input is truncated toward zero then clamped to the control's
//!   designer Minimum/Maximum (per-field constants below).
//! - `ComboBox.Sorted = true` is approximated by the case-insensitive
//!   sort inside `dialogs_edit1::window_titles_for_dialog` /
//!   `process_names_for_dialog`.
//! - `EditMoveWndForm.btnGetWndPos` resolves the caption through
//!   `PlatformHost::window_info_by_title` (`WinApi.GetHWndByCaption` +
//!   `GetWindowState` + `GetWndPosition`); [`MoveWndDraft::
//!   apply_window_probe`] applies the result data-side. The dynamic
//!   `Get current size from "<45 chars>"` button label is
//!   [`move_wnd_get_size_text`], rebuilt on `title-picked` (the specified
//!   `cmbWindows_SelectedIndexChanged`).
//! - `EditDialogBase`'s `ok`/`cancel`/`test`/`help` callbacks are NOT
//!   re-exported on the child component handles (Slint `inherits`), same
//!   as documented in `dialogs_edit3` — the `.slint` files need the
//!   `ok-pressed`/`cancel-pressed`/`test-pressed`/`help-pressed`
//!   forwarding `edit1_*.slint` already has; the shell wires them.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, MutexGuard};

use openrecorder_engine::command::{
    window_caption_is_blank, EditDialogFields, MacroCommand, SharedCommand,
};
use openrecorder_engine::commands_if::{
    IfFileExistsCommand, IfProcessExistsCommand, IfWindowExistsCommand, IfWindowInFocusCommand,
};
use openrecorder_engine::commands_wait::wait_process_name_is_blank;
use openrecorder_engine::host::PlatformHost;
use openrecorder_engine::primitives::Rect;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::dialogs_edit1::impl_focus_field;
use crate::dialogs_edit1::{
    multiline_text, notify_reject_focus, preserved_caption_field, preserved_path_field,
    preserved_single_line_field, preserved_trimmed_field, process_combo_index_for_text,
    process_combo_refresh_index, process_names_for_dialog, raw_trailing_colon_preservable,
    reject_caption_line_break, reject_caption_nul, reject_caption_unrepresentable,
    reject_escaped_last_field_unrepresentable, reject_field_line_break, reject_field_separator,
    reject_open_file_arguments_unrepresentable, reject_path_line_break,
    reject_process_name_line_break, reject_set_clipboard_text_unrepresentable,
    reject_unmatchable_regex, single_line_text, text_has_line_break, window_combo_index_for_text,
    window_combo_refresh_index, window_titles_for_dialog, CaptionTail, DialogReject,
    EditDialogHooks, FocusField, NotifyRequest,
};
/// `BaseEditIfForm` chrome texts — re-exported from `dialogs_edit3`
/// (same C# base form).
pub use crate::dialogs_edit3::{IF_TEST_ERROR_MESSAGE, IF_TEST_TITLE};
use crate::{
    EditCloseWindowForm, EditCopyFileForm, EditDelFileForm, EditFileOpenForm, EditIfFileExistsForm,
    EditIfProcessForm, EditIfWindowExistsForm, EditIfWndInFocusForm, EditIncrClipForm,
    EditMoveWndForm, EditSetClipForm, EditSwitchToWindowForm, EditTypeDateForm, EditTypeEnvirForm,
    EditTypeTextForm,
};

// `focus-field` forwarders — every batch-2 dialog's `SaveCommand`
// calls `Control.Focus()` on the offending field (MoveWnd's
// width/height check is the exception and keeps `Message`).
impl_focus_field!(
    EditFileOpenForm,
    EditCopyFileForm,
    EditDelFileForm,
    EditIfFileExistsForm,
    EditCloseWindowForm,
    EditSwitchToWindowForm,
    EditMoveWndForm,
    EditIfWindowExistsForm,
    EditIfWndInFocusForm,
    EditIfProcessForm,
    EditSetClipForm,
    EditIncrClipForm,
    EditTypeTextForm,
    EditTypeDateForm,
    EditTypeEnvirForm,
);

// ===========================================================================
// Shared helpers
// ===========================================================================

/// Lock a `SharedCommand` for dialog load/apply — recovers a poisoned
/// mutex via `into_inner()` like the batch-1 dialogs and the engine
/// (a panicked guard must not permanently break every edit dialog).
pub fn lock_command(cmd: &SharedCommand) -> Option<MutexGuard<'_, dyn MacroCommand + 'static>> {
    Some(cmd.lock().unwrap_or_else(|e| e.into_inner()))
}

/// `SaveCommand`'s `PreventFormClose = true` on the `btnTest`/
/// `btnTestLaunch` path — see [`EditDialogHooks::prevent_form_close`].
fn arm_prevent_close(hooks: &Edit2DialogHooks) {
    if let Some(cell) = &hooks.prevent_form_close {
        cell.set(true);
    }
}

/// Report a [`DialogReject`] through the shell-supplied notify hook —
/// the `MessageBox.Show` of the specified `SaveCommand` validation paths.
pub fn notify_reject(hooks: &EditDialogHooks, reject: &DialogReject) {
    let Some(notify) = &hooks.notify else {
        return;
    };
    let msg = match reject {
        DialogReject::Message(m) | DialogReject::MessageFocused { text: m, .. } => (*m).to_string(),
        DialogReject::InvalidNumber(field) => {
            format!("Invalid number in \"{field}\".")
        }
        DialogReject::WrongCommand => "This command can't be edited.".to_string(),
    };
    notify(NotifyRequest::error(msg));
}

/// `ComboBox`/`ListBox` item model for the `in`-only `window-titles` /
/// `process-names` / `env-names` properties.
pub fn string_model(items: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// Audit E3: index of `text` in a refreshed combo list, mirroring
/// `ComboBox.Text = caption` selection (case-insensitive), or -1 when
/// the current text is not in the new list. Refresh handlers must
/// recompute this after replacing the model: leaving the old
/// current-index in place highlights (and Enter-selects) whatever
/// unrelated entry now sits at that position. The window/process
/// refresh handlers now go through the regex-aware preselect
/// helpers in `dialogs_edit1`; this plain form remains for the
/// lookalike-spelling pin below.
#[cfg(test)]
fn combo_index_for_text(items: &[String], text: &str) -> i32 {
    items
        .iter()
        .position(|t| t.to_lowercase() == text.to_lowercase())
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// Environment variable names for `EditTypeEnvirForm`'s sorted combo —
/// the specified `Environment.GetEnvironmentVariables().Keys` +
/// `ComboBox.Sorted`. Non-UTF8 names are skipped (the specified `string` keys
/// can't be non-Unicode anyway).
pub fn env_var_names() -> Vec<String> {
    let mut names: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .collect();
    sort_case_insensitive(&mut names);
    names
}

/// Whether `name` names a defined variable. `var_os` panics on a
/// key containing `=` or NUL, and no environment holds such a name
/// anyway, so those spellings simply read as undefined here (the
/// dialog rejects them before this is consulted for storage).
fn env_name_defined(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0']) && std::env::var_os(name).is_some()
}

/// The defined spelling for `name`: itself when defined, else the
/// case-insensitive match among the names actually defined (the
/// `%VAR%` path-expansion rule — prefer the upper-case form, then
/// the first in sorted order — so a name typed in the case another
/// platform's environment folds still finds the variable here).
fn defined_env_spelling(name: &str) -> Option<String> {
    if env_name_defined(name) {
        return Some(name.to_string());
    }
    let folded = name.to_lowercase();
    let mut matches: Vec<String> = env_var_names()
        .into_iter()
        .filter(|key| key.to_lowercase() == folded)
        .collect();
    if matches.is_empty() {
        return None;
    }
    matches.sort();
    let upper = name.to_uppercase();
    Some(
        matches
            .iter()
            .find(|key| **key == upper)
            .cloned()
            .unwrap_or_else(|| matches[0].clone()),
    )
}

/// Resolve an authored TYPE ENVIRONMENT name against the variables
/// defined here. A spelling that already names a variable is kept
/// verbatim (a real padded or `%`-wrapped name included). One that
/// names nothing, while its trimmed form, its `%NAME%`-unwrapped
/// form, or a case variant of either names a defined variable,
/// stores that defined spelling: verbatim it would only ever miss
/// at playback and type nothing, exactly the padded-path trap
/// `path_field_text` heals. A spelling with no defined form here
/// stays verbatim — the macro may run where it is defined.
fn resolve_env_name_spelling(authored: &str) -> String {
    if env_name_defined(authored) {
        return authored.to_string();
    }
    let trimmed = authored.trim();
    if let Some(spelling) = defined_env_spelling(trimmed) {
        return spelling;
    }
    if let Some(inner) = trimmed
        .strip_prefix('%')
        .and_then(|rest| rest.strip_suffix('%'))
    {
        if !inner.is_empty() && !inner.contains('%') {
            if let Some(spelling) = defined_env_spelling(inner.trim()) {
                return spelling;
            }
        }
    }
    authored.to_string()
}

/// Same approximation `dialogs_edit1` uses for `ComboBox.Sorted` —
/// case-insensitive primary, ordinal tie-break.
fn sort_case_insensitive(items: &mut [String]) {
    items.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
}

/// Verbatim `MessageBox.Show` texts (the specified `SaveCommand` error arms).
pub const INVALID_PATH_MESSAGE: &str = "Enter a valid path please";
pub const INVALID_WINDOW_TITLE_MESSAGE: &str = "Enter a window title please";
pub const INVALID_PROCESS_NAME_MESSAGE: &str = "Enter a process name please";
pub const INVALID_TEXT_MESSAGE: &str = "Enter some text please";
pub const INVALID_CLIP_TEXT_MESSAGE: &str = "Enter valid text please";
pub const INVALID_VALUE_MESSAGE: &str = "Enter a valid value please";
pub const INVALID_SIZE_MESSAGE: &str = "Enter a valid width/height please";

/// `bool.ToString()` for the Test result box.
pub fn if_test_result_text(ok: bool) -> &'static str {
    if ok {
        "True"
    } else {
        "False"
    }
}

/// Report a `btnTest_Click` outcome through `hooks.notify` — the specified
/// `MessageBox.Show(result.ToString(), "Testing the IF-command")`
/// success arm (`Some`) and the `catch` arm's error text (`None`, e.g.
/// a non-IF command reaching the helper).
pub fn notify_if_test(hooks: &Edit2DialogHooks, result: Option<bool>) {
    let Some(notify) = &hooks.notify else {
        return;
    };
    match result {
        Some(ok) => notify(NotifyRequest::titled(
            if_test_result_text(ok),
            IF_TEST_TITLE,
        )),
        None => notify(NotifyRequest::plain(IF_TEST_ERROR_MESSAGE)),
    }
}

/// `btnGetWndPos.Text` rebuild on `cmbWindows_SelectedIndexChanged`:
/// `Get current size from "<first 45 chars of the title>"`.
pub fn move_wnd_get_size_text(title: &str) -> String {
    // First 45 chars, grapheme-safe: a cluster straddling the
    // cut drops whole instead of showing half of it.
    let head = openrecorder_app::grapheme_safe_head(title, 45);
    format!("Get current size from \"{head}\"")
}

/// `btnGetWndPos` designer text — kept when `WindowCaption` matches no
/// combo item, because `ComboBox.Text = <non-match>` leaves
/// `SelectedIndex = -1` and never fires `SelectedIndexChanged`.
const MOVE_WND_GET_SIZE_DEFAULT: &str = "Get current size from ";

// ===========================================================================
// NumericUpDown read-back (free-text port)
// ===========================================================================

/// Parse a NumericUpDown-equivalent field: decimals allowed (the specified
/// `(int)` casts truncate toward zero), unparseable -> `InvalidNumber`.
/// Uses the shared `decimal.Parse`-style parser — raw `f64::parse`
/// wrongly accepted `1e3`/`NaN`/`inf` that NumericUpDown rejects.
fn parse_num(text: &str, field: &'static str) -> Result<f64, DialogReject> {
    openrecorder_engine::parse_updown_decimal(text).ok_or(DialogReject::InvalidNumber(field))
}

/// `numX.Value` semantics: truncate to integer, clamp to the control's
/// Minimum/Maximum.
fn updown_i32(text: &str, min: i32, max: i32, field: &'static str) -> Result<i32, DialogReject> {
    Ok(parse_num(text, field)?
        .trunc()
        .clamp(min as f64, max as f64) as i32)
}

/// EditMoveWndForm rect ranges. The designer NumericUpDowns were
/// 0..=10000, which cannot represent a window on a monitor left of /
/// above the primary (negative virtual-screen coordinates) or wider
/// than 10000 px: loading such a stored rect blanked the fields to
/// "0" and a no-op OK destroyed it. X/Y therefore accept negative
/// positions and all four fields a wider bound; the `.slint` spins
/// carry the same min/max so their text sync does not rewrite the
/// displayed value.
const MOVE_WND_POS_MIN: i32 = -100_000;
const MOVE_WND_POS_MAX: i32 = 100_000;
const MOVE_WND_SIZE_MAX: i32 = 100_000;
/// EditIncrClipForm nValue Minimum=-100000 / Maximum=100000.
const INCR_CLIP_MIN: i32 = -100_000;
const INCR_CLIP_MAX: i32 = 100_000;

/// `.slint` `window-state` radio codes used by [`MoveWndDraft`]:
/// 0 maximize, 1 minimize, 2 normal.
const SLINT_STATE_MAXIMIZE: i32 = 0;
const SLINT_STATE_MINIMIZE: i32 = 1;
const SLINT_STATE_NORMAL: i32 = 2;

/// Stored `MoveWindowCommand.state` -> dialog radio: 2->Maximize,
/// 1->Minimize, 0->Normal. A stored value outside 0..=2 names no
/// radio, so it shows no selection (-1) instead of Normal:
/// showing Normal made an untouched OK write Normal back,
/// turning the unknown value into a real move/resize.
fn stored_state_to_dialog(state: i32) -> i32 {
    match state {
        2 => SLINT_STATE_MAXIMIZE,
        1 => SLINT_STATE_MINIMIZE,
        0 => SLINT_STATE_NORMAL,
        _ => -1,
    }
}

/// Dialog radio -> stored `MoveWindowCommand.state` (C#
/// `SaveCommand`: Maximize->2, Minimize->1, Normal->0).
fn dialog_state_to_stored(state: i32) -> i32 {
    match state {
        SLINT_STATE_MAXIMIZE => 2,
        SLINT_STATE_MINIMIZE => 1,
        _ => 0,
    }
}

/// `btnGetWndPos_Click` result shape: the specified maps `FormWindowState`
/// (0 normal, 1 minimized, 2 maximized — same codes as the stored
/// `state`) onto the radios; `GetWndPosition` + `LoadTextboxesFromRect`
/// run ONLY for Normal — maximized/minimized return early and leave
/// X/Y/W/H untouched. Data-side only until `PlatformHost` grows a
/// by-caption window query (see module internal notes).
pub fn move_wnd_probe(state: i32, rect: Rect) -> MoveWndProbe {
    MoveWndProbe {
        window_state: stored_state_to_dialog(state),
        rect,
    }
}

/// Result of [`move_wnd_probe`] — ready to feed [`MoveWndDraft::apply_window_probe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveWndProbe {
    /// `.slint` `window-state` radio code.
    pub window_state: i32,
    /// Window rect as edges (`Rect.X/Y` are left/top); applied only
    /// when `window_state` is Normal, like the specified early returns.
    pub rect: Rect,
}

// ===========================================================================
// OPEN FILE — EditFileOpenForm / FileOpenCommand
// ===========================================================================

/// `EditFileOpenForm` field state — mirrors the `.slint` in-out props.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileOpenDraft {
    pub path_text: String,
    pub parameters_text: String,
    pub run_as_admin: bool,
}

impl FileOpenDraft {
    /// `EditFileOpenForm_Load`.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::FileOpen(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            path_text: f.filename,
            parameters_text: f.arguments,
            run_as_admin: f.run_as_administrator,
        })
    }

    /// `SaveCommand` — blank path is rejected; parameters trim-empty
    /// becomes `""` (the specified `null`, identical on disk and to the host).
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::FileOpen(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let path = preserved_path_field(&prev.filename, &self.path_text);
        if path.normalized.is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "path",
            });
        }
        let params = preserved_single_line_field(&prev.arguments, &self.parameters_text, |text| {
            if text.trim().is_empty() {
                String::new()
            } else {
                single_line_text(text)
            }
        });
        // A preserved trailing " :" in the path is carried by
        // the writer's sacrificial form while the tail stays at
        // its load defaults (no arguments / admin off); any
        // other combination still rejects. The arguments need
        // no such exemption: their validator simulates the
        // sacrificial and anchored forms directly.
        let path_preservable = path.preserved
            && !self.run_as_admin
            && params.stored.is_empty()
            && raw_trailing_colon_preservable(&path.stored);
        if path.needs_representability_check() {
            reject_path_line_break(&self.path_text, "path")?;
        }
        if path.needs_representability_check() && !path_preservable {
            reject_field_separator(&path.stored)?;
        }
        if params.needs_representability_check() {
            reject_field_line_break(
                &self.parameters_text,
                "These parameters contain a line break, which the macro file format cannot store — they would change when the macro is saved and reloaded, launching with different parameters. Please remove the line break.",
                "parameters",
            )?;
            // The arguments anchor on the admin flag, so an
            // interior " : " reloads exact there (unlike the
            // filename above); only a flag-mimicking segment
            // still rejects.
            reject_open_file_arguments_unrepresentable(
                &path.stored,
                &params.stored,
                self.run_as_admin,
            )?;
        }
        // A NUL in either field round-trips (both are middle
        // fields) but can never launch as written: the Unix spawn
        // APIs reject it and the Windows shell would launch the
        // truncated prefix. Refuse it here like the other
        // unrepresentable spellings; playback guards hand-edited
        // files the same way. Like the caption NUL check this
        // runs even for a preserved stored value: a plain stored
        // NUL already refused on an untouched OK, but one
        // combined with a spelling the field cannot hold (CR/LF,
        // padding, quotes) normalises differently from its
        // stored form and used to skip the gated check, keeping
        // the unlaunchable value silently when only the admin
        // toggle changed.
        if path.stored.contains('\0') || params.stored.contains('\0') {
            return Err(DialogReject::Message(
                "This text cannot contain a NUL character — no program or file can be opened with one in its path or parameters. Please remove it.",
            ));
        }
        // A URL-shaped path carrying another control character
        // dispatches to its scheme handler at playback, where a
        // browser strips the control while parsing — a tab before
        // `@` silently turns the shown host into userinfo for a
        // different host. `OPEN WEBSITE` refuses the same target;
        // refuse it here too instead of storing a command that
        // opens a different address than it shows (playback guards
        // hand-edited files the same way). A tab in a local path
        // stays accepted: it is a legal file-name character.
        // Ungated like the NUL check above: a quoted/padded stored
        // spelling normalises differently and used to slip past.
        if openrecorder_engine::open_file_launch_error(&path.stored, "").is_some() {
            return Err(DialogReject::Message(
                "This path cannot contain a control character — in a web address the browser would silently remove it and open a different address than the one shown. Please remove it.",
            ));
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::FileOpen(
            openrecorder_engine::command::FileOpenDialogFields {
                filename: path.stored,
                arguments: params.stored,
                run_as_administrator: self.run_as_admin,
            },
        ));
        Ok(())
    }

    /// `SaveCommand` through the command mutex (the OK handler path).
    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// `btnTest_Click` "Test launch": `SaveCommand()` then
    /// `ProcessCommand()` — which only calls `host.open_file`. A failed
    /// save leaves the command untouched and the STORED values launch,
    /// exactly like the specified (the failed `SaveCommand` still refocuses
    /// `txPath` through `form`).
    pub fn test_launch(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &dyn FocusField,
    ) -> Option<()> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_close(hooks);
            notify_reject_focus(form, &hooks.as_edit1_hooks(), &reject);
        }
        let EditDialogFields::FileOpen(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        // `Process.Start(file)` throws when no handler exists / the
        // target is missing; the unchecked `open_file` discarded
        // that, so a failed Test launch silently did nothing.
        // Surface it like the other dialog errors (the dialog
        // itself stays open).
        if let Err(e) = host.open_file_checked(&f.filename, &f.arguments, f.run_as_administrator) {
            if let Some(notify) = &hooks.notify {
                notify(NotifyRequest::error(format!(
                    "Could not open {}: {e}",
                    f.filename
                )));
            }
        }
        Some(())
    }

    pub fn from_form(form: &EditFileOpenForm) -> Self {
        Self {
            path_text: form.get_path_text().to_string(),
            parameters_text: form.get_parameters_text().to_string(),
            run_as_admin: form.get_run_as_admin(),
        }
    }

    pub fn apply_to_form(&self, form: &EditFileOpenForm) {
        form.set_path_text(self.path_text.as_str().into());
        form.set_parameters_text(self.parameters_text.as_str().into());
        form.set_run_as_admin(self.run_as_admin);
    }
}

// ===========================================================================
// COPY FILE — EditCopyFileForm / CopyFileCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CopyFileDraft {
    pub from_text: String,
    pub to_text: String,
}

impl CopyFileDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::CopyFile(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            from_text: f.from_filename,
            to_text: f.to_filename,
        })
    }

    /// `SaveCommand` — From checked before To.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::CopyFile(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let from = preserved_path_field(&prev.from_filename, &self.from_text);
        if from.normalized.is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "from",
            });
        }
        let to = preserved_path_field(&prev.to_filename, &self.to_text);
        if to.normalized.is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "to",
            });
        }
        if from.needs_representability_check() {
            reject_path_line_break(&self.from_text, "from")?;
            reject_field_separator(&from.stored)?;
        }
        if to.needs_representability_check() {
            reject_path_line_break(&self.to_text, "to")?;
        }
        // No separator check on the destination: it is the raw
        // last field and its loader re-joins the tail, so a
        // destination path containing " : " reloads exactly
        // (the source above is a middle field and still
        // rejects it).
        // A NUL in either path round-trips (the source is a
        // middle field, an interior NUL in the destination
        // survives the last-field writer) but no filesystem
        // allows one in a file name, so the copy could only
        // error at playback. Refuse it here like OPEN FILE /
        // PLAY MACRO do. Ungated like theirs: a stored NUL
        // combined with a spelling the field cannot hold
        // (CR/LF, padding, quotes) normalises differently from
        // its stored form and would skip a gated check, keeping
        // the unusable value when only the other path changed.
        if from.stored.contains('\0') || to.stored.contains('\0') {
            return Err(DialogReject::Message(
                "This path cannot contain a NUL character — no file can be copied with one in its path. Please remove it.",
            ));
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::CopyFile(
            openrecorder_engine::command::CopyFileDialogFields {
                from_filename: from.stored,
                to_filename: to.stored,
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditCopyFileForm) -> Self {
        Self {
            from_text: form.get_from_text().to_string(),
            to_text: form.get_to_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditCopyFileForm) {
        form.set_from_text(self.from_text.as_str().into());
        form.set_to_text(self.to_text.as_str().into());
    }
}

// ===========================================================================
// DELETE FILE — EditDelFileForm / DeleteFileCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DelFileDraft {
    pub path_text: String,
}

impl DelFileDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::FilePath(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            path_text: f.filename,
        })
    }

    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::FilePath(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let path = preserved_path_field(&prev.filename, &self.path_text);
        if path.normalized.is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "path",
            });
        }
        if path.needs_representability_check() {
            reject_path_line_break(&self.path_text, "path")?;
        }
        // No separator check: DELETE FILE is a raw last field
        // whose loader re-joins the tail, so a path containing
        // " : " reloads exactly.
        // An interior NUL round-trips in this raw last field but
        // no filesystem allows one in a file name, so the delete
        // could only error at playback. Refuse any NUL here like
        // OPEN FILE / PLAY MACRO do, ungated for the same
        // preserved-spelling reason as COPY FILE above.
        if path.stored.contains('\0') {
            return Err(DialogReject::Message(
                "This path cannot contain a NUL character — no file can be deleted with one in its path. Please remove it.",
            ));
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::FilePath(
            openrecorder_engine::command::FilePathDialogFields {
                filename: path.stored,
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditDelFileForm) -> Self {
        Self {
            path_text: form.get_path_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditDelFileForm) {
        form.set_path_text(self.path_text.as_str().into());
    }
}

// ===========================================================================
// IF FILE EXISTS — EditIfFileExistsForm / IfFileExistsCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IfFileExistsDraft {
    pub path_text: String,
}

impl IfFileExistsDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::FilePath(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            path_text: f.filename,
        })
    }

    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::FilePath(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let path = preserved_path_field(&prev.filename, &self.path_text);
        if path.normalized.is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "path",
            });
        }
        if path.needs_representability_check() {
            reject_path_line_break(&self.path_text, "path")?;
        }
        // No separator check: IF FILE EXISTS is a raw last field
        // whose loader re-joins the tail, and the writer's
        // sacrificial suffix carries a trailing " :" / lone ":".
        // A NUL anywhere is refused, though — it round-trips
        // in the file (the writer shields even a trailing one),
        // but no filesystem allows one in a file name, so a plain
        // path could only error at playback and a wildcard
        // pattern carrying one would silently never match.
        // Ungated like OPEN FILE / PLAY MACRO, for the same
        // preserved-spelling reason as COPY FILE above;
        // playback guards hand-edited files the same way.
        if path.stored.contains('\0') {
            return Err(DialogReject::Message(
                "This path cannot contain a NUL character — no file can be checked with one in its path. Please remove it.",
            ));
        }
        let filename = path.stored;
        // The dialog invites wildcard patterns, but a pattern with
        // no directory part ("*.txt") can never be evaluated: the
        // directory part is empty, so playback reports an error and
        // takes the ELSE branch instead of scanning anywhere.
        // Reject a newly entered bare wildcard while the dialog is
        // still open; an unchanged stored one stays saveable so an
        // unrelated edit is not trapped (the unmatchable-regex
        // rule). A plain filename and a pattern with a directory
        // ("dir\\*.txt", ".\\*.txt") are unaffected.
        if filename != prev.filename
            && filename.contains(['*', '?'])
            && !filename.contains(['/', '\\'])
        {
            return Err(DialogReject::MessageFocused {
                text: "Enter a directory with the wildcard please — a pattern like \"*.txt\" on its own cannot be checked. Use e.g. \".\\*.txt\" for the current directory.",
                focus: "path",
            });
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::FilePath(
            openrecorder_engine::command::FilePathDialogFields { filename },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// Queued-`btnTest`-after-close guard around
    /// [`Self::test_while_open`]: Test saves the draft onto the live
    /// command before evaluating, so a Test event queued behind
    /// Cancel/X must not commit an edit the user just cancelled.
    /// `None` (nothing saved, nothing evaluated) once the dialog
    /// has closed; see [`dialog_is_open`].
    pub fn test<F: FocusField + ComponentHandle>(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &F,
    ) -> Option<bool> {
        if !dialog_is_open(form) {
            return None;
        }
        self.test_while_open(cmd, host, hooks, form)
    }

    /// `btnTest_Click`: `SaveCommand()` (validation failures are
    /// reported via `hooks.notify` and leave the command unchanged) then
    /// `EvaluateCondition()` on the effective fields. `None` when the
    /// command isn't an IF FILE EXISTS. `form` receives the specified
    /// `Control.Focus()` of a rejected save.
    fn test_while_open(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_close(hooks);
            notify_reject_focus(form, &hooks.as_edit1_hooks(), &reject);
        }
        let EditDialogFields::FilePath(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        // `eval_condition_checked`: the bare-wildcard `GetFiles("")`
        // throw maps to `None` -> "Error. Could not test the IF
        // command." instead of unwinding through the Slint callback.
        IfFileExistsCommand {
            filename: f.filename,
        }
        .eval_condition_checked(host)
    }

    pub fn from_form(form: &EditIfFileExistsForm) -> Self {
        Self {
            path_text: form.get_path_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditIfFileExistsForm) {
        form.set_path_text(self.path_text.as_str().into());
    }
}

// ===========================================================================
// Window-title dialogs — EditCloseWindowForm, EditSwitchToWindowForm,
// EditIfWindowExistsForm, EditIfWndInFocusForm
// ===========================================================================
//
// All four specified forms are identical in shape (editable caption combo +
// regex checkbox + refresh) and store `Text` verbatim after the
// blank check; they share the `WindowCaption` field payload. The draft keeps
// per-command `load`/`apply`/`test` entry points named after each form.

/// Shared field state of the four window-title dialogs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WindowTitleDraft {
    pub window_title_text: String,
    pub treat_as_regex: bool,
}

impl WindowTitleDraft {
    /// `*_Load` — any of the four caption commands.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::WindowCaption(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            window_title_text: f.window_caption,
            treat_as_regex: f.treat_as_regex,
        })
    }

    /// `SaveCommand` — blank title rejected; caption stored verbatim.
    /// Blank is the engine playback guard's definition, not a plain
    /// trim: a caption of only collation-ignorable chars (soft
    /// hyphen, zero-width space — paste artefacts `Trim` does not
    /// remove) is invisible in the list and names no window, so
    /// saving it would store a command playback errors on
    /// (CLOSE/SWITCH) or that never matches (IF WINDOW EXISTS /
    /// IN FOCUS) instead of acting on the named window.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::WindowCaption(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let caption = preserved_caption_field(
            &prev.window_caption,
            &self.window_title_text,
            prev.treat_as_regex,
            self.treat_as_regex,
        );
        if window_caption_is_blank(&caption.normalized) {
            return Err(DialogReject::MessageFocused {
                text: INVALID_WINDOW_TITLE_MESSAGE,
                focus: "windows",
            });
        }
        reject_caption_nul(&caption.stored, self.treat_as_regex)?;
        if caption.needs_representability_check() {
            reject_caption_line_break(&self.window_title_text)?;
            reject_caption_unrepresentable(
                &caption.stored,
                self.treat_as_regex,
                CaptionTail::Flag,
            )?;
        }
        reject_unmatchable_regex(
            &caption.stored,
            self.treat_as_regex,
            &prev.window_caption,
            prev.treat_as_regex,
            false,
            "windows",
        )?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::WindowCaption(
            openrecorder_engine::command::WindowCaptionDialogFields {
                window_caption: caption.stored,
                treat_as_regex: self.treat_as_regex,
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// Queued-`btnTest`-after-close guard around
    /// [`Self::test_if_window_exists_while_open`] — see [`IfFileExistsDraft::test`].
    pub fn test_if_window_exists<F: FocusField + ComponentHandle>(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &F,
    ) -> Option<bool> {
        if !dialog_is_open(form) {
            return None;
        }
        self.test_if_window_exists_while_open(cmd, host, hooks, form)
    }

    /// `btnTest_Click` for `EditIfWindowExistsForm` — `SaveCommand()`
    /// then `EvaluateCondition()` on the effective fields (see
    /// [`IfFileExistsDraft::test`]). `None` for non-caption commands.
    /// `form` receives the specified `Control.Focus()` of a rejected save.
    fn test_if_window_exists_while_open(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_close(hooks);
            notify_reject_focus(form, &hooks.as_edit1_hooks(), &reject);
        }
        let f = match guard.edit_dialog_fields()? {
            EditDialogFields::WindowCaption(f) => f,
            _ => return None,
        };
        // `eval_condition_checked`: a window-enumeration failure maps
        // to `None` -> "Error. Could not test the IF command."
        // instead of unwinding through the Slint callback.
        IfWindowExistsCommand {
            window_name: f.window_caption,
            treat_as_regex: f.treat_as_regex,
        }
        .eval_condition_checked(host)
    }

    /// Queued-`btnTest`-after-close guard around
    /// [`Self::test_if_wnd_in_focus_while_open`] — see [`IfFileExistsDraft::test`].
    pub fn test_if_wnd_in_focus<F: FocusField + ComponentHandle>(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &F,
    ) -> Option<bool> {
        if !dialog_is_open(form) {
            return None;
        }
        self.test_if_wnd_in_focus_while_open(cmd, host, hooks, form)
    }

    /// `btnTest_Click` for `EditIfWndInFocusForm`.
    fn test_if_wnd_in_focus_while_open(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_close(hooks);
            notify_reject_focus(form, &hooks.as_edit1_hooks(), &reject);
        }
        let f = match guard.edit_dialog_fields()? {
            EditDialogFields::WindowCaption(f) => f,
            _ => return None,
        };
        // `btnTest_Click` catches the `EvaluateCondition` throw (invalid
        // regex) -> "Error. Could not test the IF command." — `None`.
        IfWindowInFocusCommand {
            window_name: f.window_caption,
            treat_as_regex: f.treat_as_regex,
        }
        .eval_condition_checked(host)
    }

    // -- per-form Slint mapping -------------------------------------------

    pub fn from_close_window_form(form: &EditCloseWindowForm) -> Self {
        Self {
            window_title_text: form.get_window_title_text().to_string(),
            treat_as_regex: form.get_treat_as_regex(),
        }
    }

    pub fn apply_to_close_window_form(&self, form: &EditCloseWindowForm) {
        form.set_window_title_text(self.window_title_text.as_str().into());
        form.set_treat_as_regex(self.treat_as_regex);
    }

    pub fn from_switch_to_window_form(form: &EditSwitchToWindowForm) -> Self {
        Self {
            window_title_text: form.get_window_title_text().to_string(),
            treat_as_regex: form.get_treat_as_regex(),
        }
    }

    pub fn apply_to_switch_to_window_form(&self, form: &EditSwitchToWindowForm) {
        form.set_window_title_text(self.window_title_text.as_str().into());
        form.set_treat_as_regex(self.treat_as_regex);
    }

    pub fn from_if_window_exists_form(form: &EditIfWindowExistsForm) -> Self {
        Self {
            window_title_text: form.get_window_title_text().to_string(),
            treat_as_regex: form.get_treat_as_regex(),
        }
    }

    pub fn apply_to_if_window_exists_form(&self, form: &EditIfWindowExistsForm) {
        form.set_window_title_text(self.window_title_text.as_str().into());
        form.set_treat_as_regex(self.treat_as_regex);
    }

    pub fn from_if_wnd_in_focus_form(form: &EditIfWndInFocusForm) -> Self {
        Self {
            window_title_text: form.get_window_title_text().to_string(),
            treat_as_regex: form.get_treat_as_regex(),
        }
    }

    pub fn apply_to_if_wnd_in_focus_form(&self, form: &EditIfWndInFocusForm) {
        form.set_window_title_text(self.window_title_text.as_str().into());
        form.set_treat_as_regex(self.treat_as_regex);
    }
}

// ===========================================================================
// MOVE WINDOW — EditMoveWndForm / MoveWindowCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MoveWndDraft {
    pub window_title_text: String,
    pub treat_as_regex: bool,
    /// `.slint` `window-state`: 0 maximize, 1 minimize, 2 normal,
    /// -1 no selection (stored state outside 0..=2).
    pub window_state: i32,
    pub x_text: String,
    pub y_text: String,
    pub width_text: String,
    pub height_text: String,
}

impl MoveWndDraft {
    /// `EditMoveWndForm_Load` — `LoadTextboxesFromRect` assigns
    /// numX/numY/numWidth/numHeight (`Rect.X`=left, `Rect.Y`=top,
    /// `Rectangle.Width/Height` = edge deltas). The stored values are
    /// shown verbatim, negative positions included (see
    /// `MOVE_WND_POS_MIN`): the designer range blanked them to "0"
    /// and the next OK overwrote the stored rect with zeroes.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::MoveWindow(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            window_title_text: f.window_caption,
            treat_as_regex: f.treat_as_regex,
            window_state: stored_state_to_dialog(f.state),
            x_text: f.rect.x().to_string(),
            y_text: f.rect.y().to_string(),
            width_text: f.rect.width().to_string(),
            height_text: f.rect.height().to_string(),
        })
    }

    /// `SaveCommand` — title check, then (Normal only) non-zero
    /// width/height; numbers are truncated/clamped like the
    /// NumericUpDowns; `Rect.FromSize(x, y, w, h)` becomes edges.
    /// The title check is the engine playback guard's blank
    /// definition, not a plain trim (see
    /// [`WindowTitleDraft::apply`]): an ignorable-only caption
    /// names no window and playback errors on it.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::MoveWindow(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let caption = preserved_caption_field(
            &prev.window_caption,
            &self.window_title_text,
            prev.treat_as_regex,
            self.treat_as_regex,
        );
        if window_caption_is_blank(&caption.normalized) {
            return Err(DialogReject::MessageFocused {
                text: INVALID_WINDOW_TITLE_MESSAGE,
                focus: "windows",
            });
        }
        // Audit E4: X/Y/Width/Height are disabled unless Normal is
        // selected, so unparseable leftover text must not trap OK for
        // Maximize/Minimize (the user cannot edit disabled fields).
        // Keep the previously stored rect component, like a
        // NumericUpDown whose Value never took the invalid text.
        // Normal still rejects garbage in every field.
        let normal = self.window_state == SLINT_STATE_NORMAL;
        let coord = |text: &str, min: i32, max: i32, field: &'static str, prev: i32| {
            match updown_i32(text, min, max, field) {
                Ok(v) => Ok(v),
                Err(_) if !normal => Ok(prev),
                Err(e) => Err(e),
            }
        };
        // A stored rect component past its field bound (hand-edited
        // file; the loader carries it verbatim and playback clamps
        // it when applying) loads verbatim into the field. Keep it
        // while the field is untouched — the same out-of-range
        // preservation the other edit dialogs apply — instead of
        // rewriting it to the bound on an untouched OK, a
        // caption-only edit, or an OK while Maximize/Minimize
        // disables the fields: that rewrite changed the serialized
        // line, so a no-op edit read as dirty and the stored
        // values were lost with no undo entry. Edited text still
        // parse-and-clamps. A stored non-positive size is kept the
        // same way (the read-back clamp to 0 also made the Normal
        // check below reject an untouched OK, trapping the command
        // until a size was invented), except that switching a
        // stored Maximize/Minimize to Normal still requires a real
        // size, and an edited zero still rejects.
        let untouched_out_of_range = |text: &str, prev: i32, min: i32, max: i32| {
            (prev < min || prev > max) && text == prev.to_string()
        };
        let x = if untouched_out_of_range(
            &self.x_text,
            prev.rect.left,
            MOVE_WND_POS_MIN,
            MOVE_WND_POS_MAX,
        ) {
            prev.rect.left
        } else {
            coord(
                &self.x_text,
                MOVE_WND_POS_MIN,
                MOVE_WND_POS_MAX,
                "X",
                prev.rect.left,
            )?
        };
        let y = if untouched_out_of_range(
            &self.y_text,
            prev.rect.top,
            MOVE_WND_POS_MIN,
            MOVE_WND_POS_MAX,
        ) {
            prev.rect.top
        } else {
            coord(
                &self.y_text,
                MOVE_WND_POS_MIN,
                MOVE_WND_POS_MAX,
                "Y",
                prev.rect.top,
            )?
        };
        let newly_normal = normal && prev.state != 0;
        let keep_w = self.width_text == prev.rect.width().to_string()
            && (prev.rect.width() > MOVE_WND_SIZE_MAX
                || (prev.rect.width() <= 0 && !newly_normal));
        let keep_h = self.height_text == prev.rect.height().to_string()
            && (prev.rect.height() > MOVE_WND_SIZE_MAX
                || (prev.rect.height() <= 0 && !newly_normal));
        let w = if keep_w {
            prev.rect.width()
        } else {
            coord(
                &self.width_text,
                0,
                MOVE_WND_SIZE_MAX,
                "Width",
                prev.rect.width(),
            )?
        };
        let h = if keep_h {
            prev.rect.height()
        } else {
            coord(
                &self.height_text,
                0,
                MOVE_WND_SIZE_MAX,
                "Height",
                prev.rect.height(),
            )?
        };
        if normal && ((w == 0 && !keep_w) || (h == 0 && !keep_h)) {
            return Err(DialogReject::Message(INVALID_SIZE_MESSAGE));
        }
        reject_caption_nul(&caption.stored, self.treat_as_regex)?;
        if caption.needs_representability_check() {
            reject_caption_line_break(&self.window_title_text)?;
            reject_caption_unrepresentable(
                &caption.stored,
                self.treat_as_regex,
                CaptionTail::Move,
            )?;
        }
        reject_unmatchable_regex(
            &caption.stored,
            self.treat_as_regex,
            &prev.window_caption,
            prev.treat_as_regex,
            false,
            "windows",
        )?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::MoveWindow(
            openrecorder_engine::command::MoveWindowDialogFields {
                window_caption: caption.stored,
                treat_as_regex: self.treat_as_regex,
                // No selection (-1) is how load shows a stored
                // state outside 0..=2; keep that value verbatim
                // while it is untouched instead of writing Normal
                // over it. Picking a radio opts back into the
                // radio -> stored mapping.
                state: if (0..=2).contains(&self.window_state) {
                    dialog_state_to_stored(self.window_state)
                } else {
                    prev.state
                },
                // Wrapping edges, like the file parser: edited
                // fields are clamped (±100000 / 0..=100000), but a
                // preserved or fallback stored component can sit at
                // i32 extremes, where plain `x + w` panicked in
                // debug builds instead of keeping the stored rect.
                rect: Rect::new(x, y, x.wrapping_add(w), y.wrapping_add(h)),
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// `btnGetWndPos_Click` result application — radio always, rect
    /// fields only for Normal (the specified `return`s before
    /// `LoadTextboxesFromRect` for Maximize/Minimize).
    pub fn apply_window_probe(&mut self, probe: MoveWndProbe) {
        self.window_state = probe.window_state;
        if probe.window_state != SLINT_STATE_NORMAL {
            return;
        }
        // `LoadTextboxesFromRect` assigns numX, numY, numWidth,
        // numHeight — verbatim, so a window probed on a monitor
        // left of / above the primary keeps its negative position
        // instead of blanking to "0" (see `MOVE_WND_POS_MIN`).
        self.x_text = probe.rect.left.to_string();
        self.y_text = probe.rect.top.to_string();
        self.width_text = probe.rect.width().to_string();
        self.height_text = probe.rect.height().to_string();
    }

    pub fn from_form(form: &EditMoveWndForm) -> Self {
        Self {
            window_title_text: form.get_window_title_text().to_string(),
            treat_as_regex: form.get_treat_as_regex(),
            window_state: form.get_window_state(),
            x_text: form.get_x_text().to_string(),
            y_text: form.get_y_text().to_string(),
            width_text: form.get_width_text().to_string(),
            height_text: form.get_height_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditMoveWndForm) {
        form.set_window_title_text(self.window_title_text.as_str().into());
        form.set_treat_as_regex(self.treat_as_regex);
        form.set_window_state(self.window_state);
        form.set_x_text(self.x_text.as_str().into());
        form.set_y_text(self.y_text.as_str().into());
        form.set_width_text(self.width_text.as_str().into());
        form.set_height_text(self.height_text.as_str().into());
        // `btnGetWndPos` caption is NOT touched here: C# rebuilds it only
        // in `cmbWindows_SelectedIndexChanged` — `open_edit_move_wnd`
        // sets the initial value and `title-picked` keeps it live.
    }
}

// ===========================================================================
// IF PROCESS EXISTS — EditIfProcessForm / IfProcessExistsCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IfProcessDraft {
    pub process_name_text: String,
    pub treat_as_regex: bool,
}

impl IfProcessDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::ProcessName(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            process_name_text: f.process_name,
            treat_as_regex: f.treat_as_regex,
        })
    }

    /// `SaveCommand` — blank name rejected; stored verbatim.
    /// Blank is the engine playback guard's definition, not a
    /// plain trim: ".exe" alone (the matcher strips it to the
    /// empty pattern) and ignorable-only paste artefacts name no
    /// process, so saving one would store a condition playback
    /// always evaluates false, like WAIT FOR PROCESS.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::ProcessName(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let name = preserved_caption_field(
            &prev.process_name,
            &self.process_name_text,
            prev.treat_as_regex,
            self.treat_as_regex,
        );
        if wait_process_name_is_blank(&name.normalized) {
            return Err(DialogReject::MessageFocused {
                text: INVALID_PROCESS_NAME_MESSAGE,
                focus: "processes",
            });
        }
        reject_caption_nul(&name.stored, self.treat_as_regex)?;
        if name.needs_representability_check() {
            reject_process_name_line_break(&self.process_name_text)?;
            reject_caption_unrepresentable(&name.stored, self.treat_as_regex, CaptionTail::Flag)?;
        }
        reject_unmatchable_regex(
            &name.stored,
            self.treat_as_regex,
            &prev.process_name,
            prev.treat_as_regex,
            true,
            "processes",
        )?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::ProcessName(
            openrecorder_engine::command::ProcessNameDialogFields {
                process_name: name.stored,
                treat_as_regex: self.treat_as_regex,
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    /// Queued-`btnTest`-after-close guard around
    /// [`Self::test_while_open`]: Test saves the draft onto the live
    /// command before evaluating, so a Test event queued behind
    /// Cancel/X must not commit an edit the user just cancelled.
    /// `None` (nothing saved, nothing evaluated) once the dialog
    /// has closed; see [`dialog_is_open`].
    pub fn test<F: FocusField + ComponentHandle>(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &F,
    ) -> Option<bool> {
        if !dialog_is_open(form) {
            return None;
        }
        self.test_while_open(cmd, host, hooks, form)
    }

    /// `btnTest_Click` — see [`IfFileExistsDraft::test`].
    fn test_while_open(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &Edit2DialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_close(hooks);
            notify_reject_focus(form, &hooks.as_edit1_hooks(), &reject);
        }
        let EditDialogFields::ProcessName(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        // `btnTest_Click` catch-all: `None` on the specified throw paths
        // (empty name, invalid regex) -> "Error. Could not test...".
        IfProcessExistsCommand {
            process_name: f.process_name,
            treat_as_regex: f.treat_as_regex,
        }
        .eval_condition_checked(host)
    }

    pub fn from_form(form: &EditIfProcessForm) -> Self {
        Self {
            process_name_text: form.get_process_name_text().to_string(),
            treat_as_regex: form.get_treat_as_regex(),
        }
    }

    pub fn apply_to_form(&self, form: &EditIfProcessForm) {
        form.set_process_name_text(self.process_name_text.as_str().into());
        form.set_treat_as_regex(self.treat_as_regex);
    }
}

// ===========================================================================
// SET CLIPBOARD — EditSetClipForm / SetClipboardCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetClipDraft {
    pub clip_text: String,
    pub prompt_for_value: bool,
    pub prompt_text: String,
}

impl SetClipDraft {
    /// `EditSetClipForm_Load` — raw values (C# does not trim on load).
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::SetClipboard(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            clip_text: f.text,
            prompt_for_value: f.prompt_for_value,
            prompt_text: f.prompt_text,
        })
    }

    /// `SaveCommand` — blank clip text is only an error when NOT
    /// prompting; stored text/prompt are trimmed; the engine accessor
    /// reproduces the `PromptForValue`-clears-`Text` ordering.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::SetClipboard(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // The clip text itself is escaped on write, but the prompt
        // text after it is a raw trailing field whose loader
        // re-joins the split tail, so an interior " : " in the
        // prompt round-trips. Prompting clears the stored text,
        // so only check it when it will be kept.
        //
        // Stored padding / blank lines round-trip through the macro
        // file and playback puts them on the clipboard verbatim, but
        // saving trims, so a plain OK (or editing only the prompt)
        // used to silently rewrite the stored text trimmed — and a
        // whitespace-only stored text was rejected as blank outright,
        // trapping the dialog. Judging "untouched" by the trimmed,
        // CRLF-normalised spelling (the form returns LF for a stored
        // CRLF) keeps the stored text verbatim on such an OK; a
        // whitespace-only text counts as untouched only while the
        // field still holds that exact whitespace, so newly entered
        // blank text still rejects.
        let normalized = multiline_text(self.clip_text.trim());
        let text = if self.prompt_for_value {
            normalized.clone()
        } else if normalized.is_empty() {
            let untouched_whitespace = !prev.text.is_empty()
                && prev.text.trim().is_empty()
                && multiline_text(&self.clip_text) == multiline_text(&prev.text);
            if !untouched_whitespace {
                return Err(DialogReject::MessageFocused {
                    text: INVALID_CLIP_TEXT_MESSAGE,
                    focus: "clip",
                });
            }
            prev.text.clone()
        } else if normalized == multiline_text(prev.text.trim()) {
            prev.text.clone()
        } else {
            normalized.clone()
        };
        let prompt = preserved_trimmed_field(&prev.prompt_text, &self.prompt_text);
        if prompt.needs_representability_check() {
            reject_field_line_break(
                self.prompt_text.trim(),
                "This prompt contains a line break, which the macro file format cannot store — the prompt would change when the macro is saved and reloaded. Please remove the line break.",
                "prompt",
            )?;
        }
        // Judged against the prompt tail actually stored: a
        // trailing " :" and an overlapping " : : " reload exact
        // at the default prompt and at a changed one alike.
        if !self.prompt_for_value && text == normalized {
            reject_set_clipboard_text_unrepresentable(&text, &prompt.stored)?;
        }
        // Raw last field, loader re-joins the tail and the writer
        // carries a trailing " :" / lone ":" and shields a
        // trailing NUL (the prompt is trimmed, so "abc\0 "
        // stores one) — no separator or trailing-NUL check, like
        // the clip text above.
        cmd.apply_edit_dialog_fields(&EditDialogFields::SetClipboard(
            openrecorder_engine::command::SetClipboardDialogFields {
                text,
                prompt_for_value: self.prompt_for_value,
                prompt_text: prompt.stored,
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditSetClipForm) -> Self {
        Self {
            clip_text: form.get_clip_text().to_string(),
            prompt_for_value: form.get_prompt_for_value(),
            prompt_text: form.get_prompt_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditSetClipForm) {
        form.set_clip_text(self.clip_text.as_str().into());
        form.set_prompt_for_value(self.prompt_for_value);
        form.set_prompt_text(self.prompt_text.as_str().into());
    }
}

// ===========================================================================
// INCREMENT CLIPBOARD — EditIncrClipForm / IncrementClipboardCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IncrClipDraft {
    pub value_text: String,
}

impl IncrClipDraft {
    /// `EditIncrClipForm_Load`: `nValue.Value = Value`. The stored
    /// value loads verbatim even outside the designer
    /// -100000..=100000 range (the spin keeps out-of-range text
    /// as-is): the loader accepts the full i32 range and playback
    /// adds it verbatim, so refusing to open left such a command
    /// silently uneditable, like a cancel with no explanation.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::IncrementClipboard(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            value_text: f.value.to_string(),
        })
    }

    /// `SaveCommand` — `nValue.Value == 0` rejected; the NumericUpDown
    /// range -100000..=100000 is applied via clamp. An untouched
    /// stored value outside that range, or a stored 0, is kept
    /// verbatim instead (the `preserved_updown` pattern): it is
    /// already stored and playback honours it, so OK must not
    /// silently rewrite it to the bound or wedge on the zero
    /// check. Editing the text opts back into clamp/rejection.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IncrementClipboard(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        if (!(INCR_CLIP_MIN..=INCR_CLIP_MAX).contains(&prev.value) || prev.value == 0)
            && self.value_text == prev.value.to_string()
        {
            return Ok(());
        }
        let value = updown_i32(&self.value_text, INCR_CLIP_MIN, INCR_CLIP_MAX, "Value")?;
        if value == 0 {
            return Err(DialogReject::MessageFocused {
                text: INVALID_VALUE_MESSAGE,
                focus: "value",
            });
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::IncrementClipboard(
            openrecorder_engine::command::IncrementClipboardDialogFields { value },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditIncrClipForm) -> Self {
        Self {
            value_text: form.get_value_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditIncrClipForm) {
        form.set_value_text(self.value_text.as_str().into());
    }
}

// ===========================================================================
// TYPE TEXT — EditTypeTextForm / TypeTextCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TypeTextDraft {
    pub text_value: String,
}

impl TypeTextDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::PlainText(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self { text_value: f.text })
    }

    /// `SaveCommand` — blank rejected; text stored VERBATIM (no trim).
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::PlainText(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // The escape chain stores " : " and line breaks, and the
        // last-field writer keeps a trailing " :" / lone ":" exact,
        // but a literal " :: " or "{#crlf#}" would silently change
        // on save/reload.
        let stored = multiline_text(&self.text_value);
        // A whitespace-only stored text is real payload, not blank:
        // it round-trips through the macro file and playback pastes
        // the spaces/tabs/line break verbatim, so an untouched OK
        // must keep it instead of trapping the dialog until the
        // text is changed. Judging "untouched" after the CRLF
        // normalization covers the form returning LF for a stored
        // CRLF. Newly entered blank text (including editing a
        // stored whitespace text into different whitespace, and the
        // empty insert default) still rejects as before.
        let untouched_whitespace =
            !prev.text.is_empty() && stored == multiline_text(&prev.text);
        if stored.trim().is_empty() && !untouched_whitespace {
            return Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "text",
            });
        }
        reject_escaped_last_field_unrepresentable(&stored)?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::PlainText(
            openrecorder_engine::command::PlainTextDialogFields { text: stored },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditTypeTextForm) -> Self {
        Self {
            text_value: form.get_text_value().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditTypeTextForm) {
        form.set_text_value(self.text_value.as_str().into());
    }
}

// ===========================================================================
// TYPE DATE — EditTypeDateForm / TypeDateCommand
// ===========================================================================

/// Whether playback's date formatter accepts `format` instead of
/// throwing. Mirrors the engine's format rules: a single UTF-16
/// code unit must be a standard specifier (a single astral
/// character is a two-unit custom format and stays a literal);
/// in a custom format a quoted literal must close (a backslash
/// inside escapes the next character), "%" must be followed by a
/// character other than "%", a quote or a backslash, a backslash
/// must escape something, and an f/F fraction run past seven
/// throws. Everything else is a specifier run or literal text.
fn date_format_is_valid(format: &str) -> bool {
    if format.encode_utf16().count() == 1 {
        return format
            .chars()
            .next()
            .is_some_and(|c| "dDtTfFgGmMyYoOrRsuU".contains(c));
    }
    let chars: Vec<char> = format.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            quote @ ('"' | '\'') => {
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    match chars[i] {
                        ch if ch == quote => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        '\\' => {
                            if i + 1 >= chars.len() {
                                return false;
                            }
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                if !closed {
                    return false;
                }
            }
            '%' => match chars.get(i + 1) {
                Some(next) if !matches!(next, '%' | '\'' | '"' | '\\') => i += 2,
                _ => return false,
            },
            '\\' => {
                if i + 1 >= chars.len() {
                    return false;
                }
                i += 2;
            }
            c @ ('f' | 'F') => {
                let mut j = i;
                while j < chars.len() && chars[j] == c {
                    j += 1;
                }
                if j - i > 7 {
                    return false;
                }
                i = j;
            }
            _ => i += 1,
        }
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TypeDateDraft {
    pub format_text: String,
}

impl TypeDateDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::PlainText(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            format_text: f.text,
        })
    }

    /// `SaveCommand` — blank rejected; `FormatString` stored TRIMMED
    /// (the one text command that trims on save).
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::PlainText(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        if self.format_text.trim().is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "format",
            });
        }
        let format = preserved_trimmed_field(&prev.text, &self.format_text);
        if format.needs_representability_check() {
            reject_field_line_break(
                self.format_text.trim(),
                "This date format contains a line break, which the macro file format cannot store — the format would change when the macro is saved and reloaded. Please remove the line break.",
                "format",
            )?;
        }
        // Raw last field, loader re-joins the tail and the writer
        // carries a trailing " :" / lone ":" and shields a
        // trailing NUL (the trim above can expose one), so
        // "HH : mm", "HH :" and "HH\0" all round-trip — no
        // separator or trailing-NUL check.
        // A format playback's date formatter throws on — a single
        // character that is not a standard specifier ("H" for the
        // hour is the natural typo), an unterminated quoted
        // literal, a trailing "%" or "\", "%%", an f/F run past
        // seven — used to be accepted here and only fail when the
        // macro played, with an execution-error dialog and the
        // clipboard left cleared. Refuse a newly entered one
        // while the dialog is still open. An untouched stored
        // invalid format (hand-edited file) stays saveable, like
        // an unmatchable stored regex, so a plain OK is not
        // trapped and playback behaviour is unchanged.
        if format.stored != prev.text && !date_format_is_valid(&format.stored) {
            return Err(DialogReject::MessageFocused {
                text: "Enter a valid date format please — this format cannot be used when the macro plays. A single character must be a standard specifier (like \"d\" or \"G\"); use e.g. \"HH\" for the hour, and close any quoted text.",
                focus: "format",
            });
        }
        cmd.apply_edit_dialog_fields(&EditDialogFields::PlainText(
            openrecorder_engine::command::PlainTextDialogFields {
                text: format.stored,
            },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditTypeDateForm) -> Self {
        Self {
            format_text: form.get_format_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditTypeDateForm) {
        form.set_format_text(self.format_text.as_str().into());
    }
}

// ===========================================================================
// TYPE ENVIRONMENT — EditTypeEnvirForm / TypeEnvironmentCommand
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TypeEnvirDraft {
    pub var_name_text: String,
}

impl TypeEnvirDraft {
    /// `EditTypeEnvirForm_Load` — C# quirk: the Load handler fills the
    /// combo but NEVER writes `VarName` back into it, so the dialog
    /// always opens with an empty field (the stored name is only
    /// re-saved if the user picks/types one again).
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        if !matches!(
            cmd.edit_dialog_fields(),
            Some(EditDialogFields::PlainText(_))
        ) {
            return None;
        }
        Some(Self::default())
    }

    /// `SaveCommand` — blank rejected; `VarName` stored VERBATIM.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        if !matches!(
            cmd.edit_dialog_fields(),
            Some(EditDialogFields::PlainText(_))
        ) {
            return Err(DialogReject::WrongCommand);
        }
        if self.var_name_text.trim().is_empty() {
            return Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "var",
            });
        }
        // A line break can only arrive from the combo itself (a
        // pasted one reaches the field as a space): the macro file
        // is line-based, so that name cannot be stored exactly and
        // `single_line_text` would silently rewrite it to a
        // different, probably undefined, name. Refuse it like a
        // window caption carrying a line break — a lone `\r`
        // included: only `\n` was refused, so a defined name
        // carrying a `\r` was stored with the `\r` stripped.
        if text_has_line_break(&self.var_name_text) {
            return Err(DialogReject::MessageFocused {
                text: "This variable name contains a line break, which the macro file format cannot store — the name would change when the macro is saved and reloaded. Please type the name without the line break.",
                focus: "var",
            });
        }
        let text = single_line_text(&self.var_name_text);
        // Raw last field, loader re-joins the tail and the writer
        // carries a trailing " :" / lone ":" — no separator check.
        // But `=` and NUL can appear in no environment variable
        // name on any platform, so a name carrying either would
        // be accepted here, saved (a trailing NUL included —
        // the writer shields it), and then never found at
        // playback. Refuse it up front instead.
        if text.contains('=') || text.contains('\0') {
            return Err(DialogReject::MessageFocused {
                text: "This variable name cannot contain \"=\" or a NUL character — no environment variable can have that name, so it would never be found when the macro plays. Please remove it.",
                focus: "var",
            });
        }
        let text = resolve_env_name_spelling(&text);
        cmd.apply_edit_dialog_fields(&EditDialogFields::PlainText(
            openrecorder_engine::command::PlainTextDialogFields { text },
        ));
        Ok(())
    }

    pub fn commit(&self, cmd: &SharedCommand) -> Result<(), DialogReject> {
        let mut guard = lock_command(cmd).ok_or(DialogReject::WrongCommand)?;
        self.apply(&mut *guard)
    }

    pub fn from_form(form: &EditTypeEnvirForm) -> Self {
        Self {
            var_name_text: form.get_var_name_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditTypeEnvirForm) {
        form.set_var_name_text(self.var_name_text.as_str().into());
    }
}

// ===========================================================================
// open_edit2_* — instantiate + populate + wire + show lifecycle
// ===========================================================================
//
// Each returns `Ok(Some(form))` with the shown component handle once the
// window is up, `Ok(None)` when the command isn't the matching editable
// type (the specified `ShowDialog` never opens — the shell treats it as
// Cancelled). The handle is returned so the shell can attach
// `on_ok_pressed`/`on_cancel_pressed`/`on_test_pressed`/`on_help_pressed`
// via `attach_ok_cancel`, reusing the `*Draft::from_form`/`apply`/`commit`/
// `test_*` helpers here.
//
// What IS wired now: every dialog-specific callback the `.slint` files
// actually declare — `browse-*` file pickers, `refresh-list` window/
// process dropdowns, `get-size` (MOVE WINDOW) and `test-launch`
// (OPEN FILE) — plus the `in`-only list models.

/// Which browse button fired — the specified `OpenFileDialog`/`SaveFileDialog`
/// selection per field. `CopyFileTo` is the only save-dialog target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseTarget {
    /// `EditFileOpenForm.btnBrowse`.
    FileOpenPath,
    /// `EditCopyFileForm.btnBrowseFrom`.
    CopyFileFrom,
    /// `EditCopyFileForm.btnBrowseTo`.
    CopyFileTo,
    /// `EditDelFileForm.btnBrowse`.
    DelFilePath,
    /// `EditIfFileExistsForm.btnBrowse`.
    IfFileExistsPath,
}

/// `EditMoveWndForm.btnGetWndPos` probe — `None` leaves the fields alone.
pub type WindowProbeHook = dyn Fn(&str) -> Option<MoveWndProbe>;

/// Side-effects the shell supplies for the batch-2 dialogs that have no
/// `PlatformHost`/`EditDialogHooks` equivalent. `None` fields are no-ops.
#[derive(Clone, Default)]
pub struct Edit2DialogHooks {
    /// `MessageBox.Show` — validation errors surfaced through the
    /// `test_*`/`test_launch` helpers (same role as
    /// [`EditDialogHooks::notify`]).
    pub notify: Option<Rc<dyn Fn(NotifyRequest)>>,
    /// The browse-button file picker (`OpenFileDialog`/`SaveFileDialog`
    /// in C#), seeded from the field's current text plus the stored
    /// value it was loaded from: while the field is untouched the
    /// stored spelling seeds the picker, since the single-line
    /// field mangles a stored CR/LF directory component (LF becomes
    /// a space, CR is dropped) and seeding from the shown text
    /// opened the picker in a namesake or ancestor folder instead
    /// of the file's real folder. The third argument is the field
    /// text as first displayed: text edited away from it seeds
    /// from the typed spelling even when it normalises alike (a
    /// CR-less namesake of a stored CR folder). `Some(path)` fills
    /// the matching text field; `None` leaves it untouched (picker cancelled,
    /// so an untouched field still commits verbatim on OK).
    pub pick_file: Option<Rc<dyn Fn(BrowseTarget, &str, &str, &str) -> Option<String>>>,
    /// `EditMoveWndForm.btnGetWndPos` — resolves the window caption to
    /// its state + rect via `PlatformHost::window_info_by_title`
    /// (`WinApi.GetHWndByCaption` + `GetWindowState` +
    /// `GetWndPosition`). `None` leaves the fields alone.
    pub window_probe: Option<Rc<WindowProbeHook>>,
    /// See [`EditDialogHooks::mark_dirty`] — same `WasChanged`-before-
    /// validation quirk, forwarded through [`Self::as_edit1_hooks`].
    pub mark_dirty: Option<Rc<dyn Fn()>>,
    /// See [`EditDialogHooks::prevent_form_close`] — the specified
    /// `PreventFormClose` latch armed by a FAILED `SaveCommand` on the
    /// `btnTest`/`btnTestLaunch` path; consumed once by the next close
    /// attempt (wired in `dialog_shell::attach_ok_cancel`).
    pub prevent_form_close: Option<Rc<Cell<bool>>>,
}

impl Edit2DialogHooks {
    /// Bridge to the batch-1 [`EditDialogHooks`] shape used by
    /// [`FileOpenDraft::test_launch`].
    fn as_edit1_hooks(&self) -> EditDialogHooks {
        EditDialogHooks {
            notify: self.notify.clone(),
            hide_recorder: None,
            set_main_hidden: None,
            mark_dirty: self.mark_dirty.clone(),
            prevent_form_close: self.prevent_form_close.clone(),
        }
    }
}

/// Whether a batch-2 dialog is still open. The shell owns the
/// OK/Cancel/native-X once-guard (`attach_ok_cancel`), so the
/// auxiliary callbacks wired here have no session flag to check —
/// but every close path hides the window before a queued event can
/// run (OK/Cancel call `hide()`, native X answers `HideWindow`),
/// while a validation-rejected OK and a close cancelled by the
/// armed prevent-close latch keep the dialog shown. Visibility is
/// therefore the open/closed signal: a queued browse/Test-launch/
/// refresh/get-size event arriving after the close must not open a
/// picker, launch a file, or act on the hidden form, and retries
/// after a rejected OK stay live.
fn dialog_is_open<C: ComponentHandle + ?Sized>(form: &C) -> bool {
    form.window().is_visible()
}

/// Run the `pick_file` hook for `target` and, on `Some(path)`, write it
/// into the matching form field. A `None` pick (dialog cancelled) or a
/// missing hook leaves the field untouched. A browse event queued
/// behind the dialog's close opens no picker, and a close processed
/// while the picker was up drops the write-back instead of filling
/// the hidden form.
fn apply_browse<C, G, F>(
    form_weak: &slint::Weak<C>,
    hooks: &Edit2DialogHooks,
    target: BrowseTarget,
    stored: &str,
    initial_display: &str,
    get_text: G,
    set_text: F,
) where
    C: slint::ComponentHandle,
    G: FnOnce(&C) -> String,
    F: FnOnce(&C, &str),
{
    let Some(form) = form_weak.upgrade() else {
        return;
    };
    if !dialog_is_open(&form) {
        return;
    }
    let Some(pick) = &hooks.pick_file else {
        return;
    };
    let current = get_text(&form);
    let Some(path) = pick(target, &current, stored, initial_display) else {
        return;
    };
    if dialog_is_open(&form) {
        set_text(&form, &path);
    }
}

/// `OPEN FILE` — `EditFileOpenForm`. `host` backs the "Test launch"
/// button (`btnTest` -> `SaveCommand` + `ProcessCommand`).
pub fn open_edit_file_open(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditFileOpenForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| FileOpenDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditFileOpenForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let stored = draft.path_text.clone();
        let initial_display = form.get_path_text().to_string();
        form.on_browse_file(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                apply_browse(
                    &weak,
                    &hooks,
                    BrowseTarget::FileOpenPath,
                    &stored,
                    &initial_display,
                    |f| f.get_path_text().to_string(),
                    |f, p| f.set_path_text(p.into()),
                );
            })
        });
    }
    {
        let weak = form.as_weak();
        let cmd = cmd.clone();
        let host = host.clone();
        let hooks2 = hooks.clone();
        form.on_test_launch(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // Queued behind Cancel/X: Test launch saves the
                // draft onto the live command and launches it, so it
                // must not run once the dialog has closed.
                if !dialog_is_open(&f) {
                    return;
                }
                FileOpenDraft::from_form(&f).test_launch(&cmd, &*host, &hooks2, &f);
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditFileOpenForm_Load`: `ActiveControl = txPath`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `COPY FILE` — `EditCopyFileForm`.
pub fn open_edit_copy_file(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditCopyFileForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| CopyFileDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditCopyFileForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let stored = draft.from_text.clone();
        let initial_display = form.get_from_text().to_string();
        form.on_browse_from(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                apply_browse(
                    &weak,
                    &hooks,
                    BrowseTarget::CopyFileFrom,
                    &stored,
                    &initial_display,
                    |f| f.get_from_text().to_string(),
                    |f, p| f.set_from_text(p.into()),
                );
            })
        });
    }
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let stored = draft.to_text.clone();
        let initial_display = form.get_to_text().to_string();
        form.on_browse_to(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                apply_browse(
                    &weak,
                    &hooks,
                    BrowseTarget::CopyFileTo,
                    &stored,
                    &initial_display,
                    |f| f.get_to_text().to_string(),
                    |f, p| f.set_to_text(p.into()),
                );
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditCopyFileForm_Load`: `ActiveControl = txPath` (the "From" field).
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `DELETE FILE` — `EditDelFileForm`.
pub fn open_edit_del_file(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditDelFileForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| DelFileDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditDelFileForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let stored = draft.path_text.clone();
        let initial_display = form.get_path_text().to_string();
        form.on_browse_file(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                apply_browse(
                    &weak,
                    &hooks,
                    BrowseTarget::DelFilePath,
                    &stored,
                    &initial_display,
                    |f| f.get_path_text().to_string(),
                    |f, p| f.set_path_text(p.into()),
                );
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditDelFileForm_Load`: `ActiveControl = txPath`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `IF FILE EXISTS` — `EditIfFileExistsForm`.
pub fn open_edit_if_file_exists(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditIfFileExistsForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| IfFileExistsDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditIfFileExistsForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let stored = draft.path_text.clone();
        let initial_display = form.get_path_text().to_string();
        form.on_browse_file(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                apply_browse(
                    &weak,
                    &hooks,
                    BrowseTarget::IfFileExistsPath,
                    &stored,
                    &initial_display,
                    |f| f.get_path_text().to_string(),
                    |f, p| f.set_path_text(p.into()),
                );
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfFileExistsForm_Load`: `ActiveControl = txPath`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

// -- window-title dialogs (CLOSE / SWITCH / IF WINDOW EXISTS / IN FOCUS) --
//
// All four share `WindowTitleDraft`, the `window-titles` model and the
// `refresh-list` callback; only the component type and per-form
// `from_*`/`apply_to_*` names differ.

/// `CLOSE WINDOW` — `EditCloseWindowForm`.
pub fn open_edit_close_window(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditCloseWindowForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| WindowTitleDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditCloseWindowForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_close_window_form(&form);
    let titles = window_titles_for_dialog(&**host);
    // `cmbWindows.Text = caption` selects the matching item — mirror
    // `SelectedIndex`, exact-only in regex mode (see
    // `window_combo_index_for_text`).
    let idx =
        window_combo_index_for_text(&titles, &draft.window_title_text, draft.treat_as_regex);
    form.set_window_titles(string_model(titles));
    form.set_window_title_index(idx);
    {
        let weak = form.as_weak();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    let titles = window_titles_for_dialog(&*host);
                    let idx = window_combo_refresh_index(
                        &titles,
                        &f.get_window_title_text(),
                        loaded_treat_as_regex,
                        f.get_treat_as_regex(),
                    );
                    f.set_window_titles(string_model(titles));
                    f.set_window_title_index(idx);
                }
            })
        });
    }
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditCloseWindowForm_Load` sets no `ActiveControl` — the desktop UI
    // focuses the first tab stop, `btnOk` (TabIndex 0).
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `SWITCH TO WINDOW` — `EditSwitchToWindowForm`.
pub fn open_edit_switch_to_window(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditSwitchToWindowForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| WindowTitleDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditSwitchToWindowForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_switch_to_window_form(&form);
    let titles = window_titles_for_dialog(&**host);
    // Same `ComboBox.Text` -> `SelectedIndex` mirror as wait-for-window.
    let idx =
        window_combo_index_for_text(&titles, &draft.window_title_text, draft.treat_as_regex);
    form.set_window_titles(string_model(titles));
    form.set_window_title_index(idx);
    {
        let weak = form.as_weak();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    let titles = window_titles_for_dialog(&*host);
                    let idx = window_combo_refresh_index(
                        &titles,
                        &f.get_window_title_text(),
                        loaded_treat_as_regex,
                        f.get_treat_as_regex(),
                    );
                    f.set_window_titles(string_model(titles));
                    f.set_window_title_index(idx);
                }
            })
        });
    }
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // BaseEditForm leaves `ActiveControl` on btnOk.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `IF WINDOW EXISTS` — `EditIfWindowExistsForm`.
pub fn open_edit_if_window_exists(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditIfWindowExistsForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| WindowTitleDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditIfWindowExistsForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_if_window_exists_form(&form);
    let titles = window_titles_for_dialog(&**host);
    // Same `ComboBox.Text` -> `SelectedIndex` mirror as wait-for-window.
    let idx =
        window_combo_index_for_text(&titles, &draft.window_title_text, draft.treat_as_regex);
    form.set_window_titles(string_model(titles));
    form.set_window_title_index(idx);
    {
        let weak = form.as_weak();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    let titles = window_titles_for_dialog(&*host);
                    let idx = window_combo_refresh_index(
                        &titles,
                        &f.get_window_title_text(),
                        loaded_treat_as_regex,
                        f.get_treat_as_regex(),
                    );
                    f.set_window_titles(string_model(titles));
                    f.set_window_title_index(idx);
                }
            })
        });
    }
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfWindowExistsForm_Load`: `ActiveControl = cmbWindows`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `IF WINDOW IN FOCUS` — `EditIfWndInFocusForm`.
pub fn open_edit_if_wnd_in_focus(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditIfWndInFocusForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| WindowTitleDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditIfWndInFocusForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_if_wnd_in_focus_form(&form);
    let titles = window_titles_for_dialog(&**host);
    // Same `ComboBox.Text` -> `SelectedIndex` mirror as wait-for-window.
    let idx =
        window_combo_index_for_text(&titles, &draft.window_title_text, draft.treat_as_regex);
    form.set_window_titles(string_model(titles));
    form.set_window_title_index(idx);
    {
        let weak = form.as_weak();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    let titles = window_titles_for_dialog(&*host);
                    let idx = window_combo_refresh_index(
                        &titles,
                        &f.get_window_title_text(),
                        loaded_treat_as_regex,
                        f.get_treat_as_regex(),
                    );
                    f.set_window_titles(string_model(titles));
                    f.set_window_title_index(idx);
                }
            })
        });
    }
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfWndInFocusForm_Load`: `ActiveControl = cmbWindows`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `MOVE WINDOW` — `EditMoveWndForm`. `host` supplies the title list;
/// `hooks.window_probe` backs `btnGetWndPos`.
pub fn open_edit_move_wnd(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditMoveWndForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| MoveWndDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditMoveWndForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let titles = window_titles_for_dialog(&**host);
    // `EditMoveWndForm_Load`: `cmbWindows.Text = WindowCaption` sets
    // `SelectedIndex` — and fires the `btnGetWndPos` caption rebuild —
    // ONLY when the caption exactly matches a listed window (the desktop UI
    // `ComboBox.Text` matching is case-insensitive). A non-match keeps
    // the designer text.
    let matched = titles
        .iter()
        .any(|t| t.to_lowercase() == draft.window_title_text.to_lowercase());
    form.set_get_size_text(
        (if matched {
            move_wnd_get_size_text(&draft.window_title_text)
        } else {
            MOVE_WND_GET_SIZE_DEFAULT.to_string()
        })
        .as_str()
        .into(),
    );
    // `cmbWindows.Text` also selects the matching item — mirror
    // `SelectedIndex` alongside the `matched` caption check above.
    let idx =
        window_combo_index_for_text(&titles, &draft.window_title_text, draft.treat_as_regex);
    form.set_window_titles(string_model(titles));
    form.set_window_title_index(idx);
    {
        let weak = form.as_weak();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    let titles = window_titles_for_dialog(&*host);
                    let idx = window_combo_refresh_index(
                        &titles,
                        &f.get_window_title_text(),
                        loaded_treat_as_regex,
                        f.get_treat_as_regex(),
                    );
                    f.set_window_titles(string_model(titles));
                    f.set_window_title_index(idx);
                }
            })
        });
    }
    {
        // `cmbWindows_SelectedIndexChanged` — dropdown pick (mouse or
        // Enter) rebuilds the `btnGetWndPos` caption from the item text.
        let weak = form.as_weak();
        form.on_title_picked(move |title| {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    f.set_get_size_text(move_wnd_get_size_text(title.as_str()).as_str().into());
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let probe = hooks.window_probe.clone();
        form.on_get_size(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                let (Some(f), Some(probe)) = (weak.upgrade(), probe.as_ref()) else {
                    return;
                };
                if !dialog_is_open(&f) {
                    return;
                }
                let title = f.get_window_title_text().to_string();
                let Some(p) = probe(&title) else {
                    return;
                };
                let mut d = MoveWndDraft::from_form(&f);
                d.apply_window_probe(p);
                d.apply_to_form(&f);
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // BaseEditForm leaves `ActiveControl` on btnOk.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `IF PROCESS EXISTS` — `EditIfProcessForm`.
pub fn open_edit_if_process(
    cmd: &SharedCommand,
    host: &Arc<dyn PlatformHost>,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditIfProcessForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| IfProcessDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditIfProcessForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let names = process_names_for_dialog(&**host);
    // `ComboBox.Text` -> `SelectedIndex` mirror, exact-only in
    // regex mode (see `process_combo_index_for_text`).
    let idx =
        process_combo_index_for_text(&names, &draft.process_name_text, draft.treat_as_regex);
    form.set_process_names(string_model(names));
    form.set_process_name_index(idx);
    {
        let weak = form.as_weak();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    if !dialog_is_open(&f) {
                        return;
                    }
                    let names = process_names_for_dialog(&*host);
                    let idx = process_combo_refresh_index(
                        &names,
                        &f.get_process_name_text(),
                        loaded_treat_as_regex,
                        f.get_treat_as_regex(),
                    );
                    f.set_process_names(string_model(names));
                    f.set_process_name_index(idx);
                }
            })
        });
    }
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfProcessForm_Load`: `ActiveControl = cmbProcesses`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `SET CLIPBOARD` — `EditSetClipForm`.
pub fn open_edit_set_clip(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditSetClipForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| SetClipDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditSetClipForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditSetClipForm_Load`: `ActiveControl = txClipboardText`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `INCREMENT CLIPBOARD` — `EditIncrClipForm`.
pub fn open_edit_incr_clip(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditIncrClipForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| IncrClipDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditIncrClipForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditIncrClipForm_Load`: `ActiveControl = nValue`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `TYPE TEXT` — `EditTypeTextForm`.
pub fn open_edit_type_text(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditTypeTextForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| TypeTextDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditTypeTextForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditTypeTextForm_Load`: `ActiveControl = txText`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `TYPE DATE` — `EditTypeDateForm`.
pub fn open_edit_type_date(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditTypeDateForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| TypeDateDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditTypeDateForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditTypeDateForm_Load`: `ActiveControl = txFormat`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

/// `TYPE ENVIRONMENT` — `EditTypeEnvirForm`. The sorted env-var combo
/// is populated once at open (the specified fills it in `Load`; there is no
/// refresh button).
pub fn open_edit_type_envir(
    cmd: &SharedCommand,
    hooks: Edit2DialogHooks,
) -> Result<Option<EditTypeEnvirForm>, slint::PlatformError> {
    let draft = match lock_command(cmd).and_then(|c| TypeEnvirDraft::load(&*c)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let form = EditTypeEnvirForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    form.set_env_names(string_model(env_var_names()));
    let _ = hooks;
    crate::dialog_shell::show_centered(&form)?;
    // `EditTypeEnvirForm_Load`: `ActiveControl = cmbVarName`.
    form.invoke_focus_primary();
    Ok(Some(form))
}

// ===========================================================================
// Tests — every draft's field mapping against the real command structs
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::backends::MockHost;
    use openrecorder_engine::commands::input::{
        IncrementClipboardCommand, SetClipboardCommand, TypeDateCommand, TypeEnvironmentCommand,
        TypeTextCommand,
    };
    use openrecorder_engine::commands::misc::{
        CloseWindowCommand, CopyFileCommand, DeleteFileCommand, FileOpenCommand, MoveWindowCommand,
        SwitchToWindowCommand,
    };
    use openrecorder_engine::mcr;
    use std::sync::{Arc, Mutex};

    fn shared<C: MacroCommand + 'static>(cmd: C) -> SharedCommand {
        Arc::new(Mutex::new(cmd))
    }

    fn fields(cmd: &SharedCommand) -> EditDialogFields {
        lock_command(cmd).unwrap().edit_dialog_fields().unwrap()
    }

    /// Draft tests have no Slint form — a no-op [`FocusField`].
    struct NoFocus;
    impl FocusField for NoFocus {
        fn focus_field(&self, _key: &str) {}
    }

    #[test]
    fn combo_index_for_text_does_not_fold_lookalike_spellings() {
        // Same rule as dialogs_edit1: preselect is case-insensitive
        // only. Folding space separators / decomposed / invisible
        // spellings would rewrite the stored window/process pattern
        // from the list item on refresh (index syncs field text).
        let items = vec!["Log Off".to_string(), "Caf\u{e9}".to_string()];
        assert_eq!(combo_index_for_text(&items, "log off"), 0);
        assert_eq!(combo_index_for_text(&items, "Log\u{a0}Off"), -1);
        assert_eq!(combo_index_for_text(&items, "Cafe\u{301}"), -1);
        assert_eq!(combo_index_for_text(&items, "Log\u{200b} Off"), -1);
    }

    // -- OPEN FILE ---------------------------------------------------------

    #[test]
    fn file_open_load_apply_roundtrip() {
        let cmd = shared(FileOpenCommand {
            filename: "C:\\app.exe".into(),
            arguments: "--flag".into(),
            run_as_administrator: true,
        });
        let draft = FileOpenDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(draft.path_text, "C:\\app.exe");
        assert_eq!(draft.parameters_text, "--flag");
        assert!(draft.run_as_admin);

        let mut d = draft.clone();
        d.path_text = "D:\\tool.exe".into();
        d.parameters_text = "  ".into(); // trims empty -> stored ""
        d.run_as_admin = false;
        d.commit(&cmd).unwrap();
        let c = lock_command(&cmd).unwrap();
        assert_eq!(c.command_name(), "OPEN FILE");
        assert_eq!(c.to_line(), "OPEN FILE : D:\\tool.exe :  : 0");
    }

    #[test]
    fn file_open_rejects_blank_path() {
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        let draft = FileOpenDraft {
            path_text: "   ".into(),
            parameters_text: String::new(),
            run_as_admin: true,
        };
        assert_eq!(
            draft.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "path",
            })
        );
        // Command untouched.
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f) if f.filename == "orig"
        ));
    }

    #[test]
    fn file_open_rejects_nul_in_path_or_parameters() {
        // Regression: a NUL pasted into the path or parameters
        // round-tripped (both are middle fields) into playback,
        // where the Windows shell launched the truncated prefix
        // and the Unix spawn APIs rejected the value. The dialog
        // refuses it and leaves the command untouched; a tab in
        // the path (a legal Unix file-name character) stays
        // accepted.
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        for draft in [
            FileOpenDraft {
                path_text: "/bin/true\0evil".into(),
                parameters_text: String::new(),
                run_as_admin: true,
            },
            FileOpenDraft {
                path_text: "/bin/true".into(),
                parameters_text: "--flag\0evil".into(),
                run_as_admin: false,
            },
            FileOpenDraft {
                path_text: "\0".into(),
                parameters_text: String::new(),
                run_as_admin: false,
            },
        ] {
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "draft {draft:?} must be rejected"
            );
        }
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f) if f.filename == "orig"
        ));
        FileOpenDraft {
            path_text: "/tmp/my\tfile.txt".into(),
            parameters_text: "--flag".into(),
            run_as_admin: false,
        }
        .commit(&cmd)
        .unwrap();
    }

    #[test]
    fn file_open_rejects_stored_nul_combined_with_unholdable_spelling() {
        // Regression: a plain stored NUL refused on an untouched
        // OK, but one combined with a spelling the field cannot
        // hold (quotes, padding, CR/LF) normalises differently
        // from its stored form and skipped the gated NUL check —
        // toggling only Run-as-administrator kept the
        // unlaunchable value silently. The same slip kept a
        // quoted URL-shaped path whose tab the browser would
        // strip, changing the host. Both refuse now, command
        // untouched; a preserved CR/LF path with no NUL stays
        // accepted verbatim.
        for (filename, arguments, path_text, parameters_text) in [
            ("\"/bin/true\0evil\"", "", "\"/bin/true\0evil\"", ""),
            (" /bin/true\0evil ", "", " /bin/true\0evil ", ""),
            ("/bin/true\0evil\r\n", "", "/bin/true\0evil\r ", ""),
            (
                "/bin/true",
                "--flag\0evil\r\n",
                "/bin/true",
                "--flag\0evil\r ",
            ),
            (
                "\"https://good.example\t@evil.example\"",
                "",
                "\"https://good.example\t@evil.example\"",
                "",
            ),
        ] {
            let cmd = shared(FileOpenCommand {
                filename: filename.into(),
                arguments: arguments.into(),
                run_as_administrator: false,
            });
            let draft = FileOpenDraft {
                path_text: path_text.into(),
                parameters_text: parameters_text.into(),
                run_as_admin: true,
            };
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "stored {filename:?} / {arguments:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::FileOpen(ref f)
                    if f.filename == filename && f.arguments == arguments
                        && !f.run_as_administrator
            ));
        }
        let cmd = shared(FileOpenCommand {
            filename: "dir/my\r\napp.exe".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        FileOpenDraft {
            path_text: "dir/my\r app.exe".into(),
            parameters_text: String::new(),
            run_as_admin: true,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f)
                if f.filename == "dir/my\r\napp.exe" && f.run_as_administrator
        ));
    }

    #[test]
    fn file_open_rejects_control_characters_in_url_shaped_path() {
        // Regression: `OPEN WEBSITE` refused a URL carrying a tab
        // (browsers strip it, so the host after the `@` is the one
        // visited), but the same target pasted into `OPEN FILE`
        // was stored and dispatched to the scheme handler at
        // playback, opening a different address than the command
        // list shows. The dialog refuses it and leaves the command
        // untouched; a tab in a local path and an ordinary URL
        // stay accepted.
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        for path_text in [
            "https://good.example\t@evil.example",
            "\"https://good.example\t@evil.example\"",
            "mailto:a@example.com\u{1}",
        ] {
            let draft = FileOpenDraft {
                path_text: path_text.into(),
                parameters_text: String::new(),
                run_as_admin: false,
            };
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "path {path_text:?} must be rejected"
            );
        }
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f) if f.filename == "orig"
        ));
        for path_text in ["/tmp/my\tfile.txt", "https://example.com/a b"] {
            FileOpenDraft {
                path_text: path_text.into(),
                parameters_text: String::new(),
                run_as_admin: false,
            }
            .commit(&cmd)
            .unwrap();
        }
    }

    #[test]
    fn path_fields_strip_quoted_and_padded_paste_spelling() {
        // Regression: a path pasted in the quoted "copy as path"
        // spelling (or with stray surrounding spaces) was stored
        // verbatim and then missed at playback, silently. Every
        // path dialog stores the intended unquoted path; a quoted
        // empty string is blank, and a quote inside the name (or in
        // OPEN FILE arguments, where quoting is real syntax) stays.
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        FileOpenDraft {
            path_text: "  \"C:\\my dir\\app.exe\"  ".into(),
            parameters_text: "\"a b\"".into(),
            run_as_admin: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "OPEN FILE : C:\\my dir\\app.exe : \"a b\" : 0"
        );
        for blank in ["\"\"", "\"  \""] {
            let draft = FileOpenDraft {
                path_text: blank.into(),
                ..Default::default()
            };
            assert!(matches!(
                draft.commit(&cmd),
                Err(DialogReject::MessageFocused { focus: "path", .. })
            ));
        }

        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        CopyFileDraft {
            from_text: "\"from dir\\a.txt\"".into(),
            to_text: "  to dir\\b.txt  ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "COPY FILE : from dir\\a.txt : to dir\\b.txt"
        );

        let cmd = shared(DeleteFileCommand {
            filename: "orig".into(),
        });
        DelFileDraft {
            path_text: "\"gone.txt\"".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "DELETE FILE : gone.txt"
        );
        // A quote inside the name is data, not paste wrapping.
        DelFileDraft {
            path_text: "\"a\"b.txt\"".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "DELETE FILE : \"a\"b.txt\""
        );

        let cmd = shared(IfFileExistsCommand {
            filename: "orig".into(),
        });
        IfFileExistsDraft {
            path_text: " \"dir\\*.txt\" ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF FILE EXISTS : dir\\*.txt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn path_field_keeps_literal_quoted_file_that_exists() {
        // A Unix file really named with surrounding quotes wins
        // verbatim over stripping, matching playback resolution.
        let dir = std::env::temp_dir().join(format!("or_edit2_quoted_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let literal = dir.join("\"keep.txt\"");
        std::fs::write(&literal, b"x").unwrap();
        let cmd = shared(DeleteFileCommand {
            filename: "orig".into(),
        });
        DelFileDraft {
            path_text: literal.to_string_lossy().into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            format!("DELETE FILE : {}", literal.display())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_fields_reject_field_separator() {
        // Raw `.mcr` fields store " :: " literally, so a typed
        // " : " re-splits on save/reload wherever the loader does
        // not re-join the tail: the OPEN FILE filename and the
        // COPY FILE source (both middle fields) reject it and
        // leave the command untouched. The COPY FILE destination
        // and DELETE FILE path are raw LAST fields whose loader
        // re-joins the tail, so an interior " : " is exact there
        // and must be accepted (a Unix path such as
        // `/tmp/report : final.txt`); literal " :: " stays
        // accepted everywhere raw. (OPEN FILE arguments anchor on
        // the admin flag — see
        // `caption_and_open_file_separator_accepted_when_engine_exact`.)
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        for draft in [FileOpenDraft {
            path_text: "a : b.exe".into(),
            ..Default::default()
        }] {
            assert!(matches!(draft.commit(&cmd), Err(DialogReject::Message(_))));
        }
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f) if f.filename == "orig"
        ));
        let ok = FileOpenDraft {
            path_text: "a :: b.exe".into(),
            parameters_text: "arg :: val".into(),
            ..Default::default()
        };
        ok.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "OPEN FILE : a :: b.exe : arg :: val : 0"
        );

        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        let draft = CopyFileDraft {
            from_text: "a : b.txt".into(),
            to_text: "c.txt".into(),
        };
        assert!(draft.commit(&cmd).is_err());
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "COPY FILE : a : b");
        let draft = CopyFileDraft {
            from_text: "a.txt".into(),
            to_text: "/tmp/report : final.txt".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "COPY FILE : a.txt : /tmp/report : final.txt");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(DeleteFileCommand {
            filename: "orig".into(),
        });
        let draft = DelFileDraft {
            path_text: "/tmp/report : final.txt".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "DELETE FILE : /tmp/report : final.txt");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        // IF FILE EXISTS shares the FilePath payload and the same
        // re-joined-tail rule.
        let cmd = shared(IfFileExistsCommand {
            filename: "orig".into(),
        });
        let draft = IfFileExistsDraft {
            path_text: "a : b.txt".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "IF FILE EXISTS : a : b.txt");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        // SET CLIPBOARD prompt text, TYPE DATE format and TYPE
        // ENVIRONMENT name are raw LAST fields whose loader
        // re-joins the split tail, so an interior " : " is
        // representable and must be accepted (and reload as-is);
        // a trailing " :" is carried by the writer's sacrificial
        // suffix and must be accepted too.
        let cmd = shared(SetClipboardCommand::new("orig"));
        let draft = SetClipDraft {
            clip_text: "a : b".into(),
            prompt_for_value: true,
            prompt_text: "Enter : value".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        let draft = SetClipDraft {
            prompt_text: "Enter :".into(),
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert!(line.ends_with(" : 1 : Enter : :"), "{line}");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(TypeDateCommand {
            format_string: "yyyy".into(),
        });
        let draft = TypeDateDraft {
            format_text: "HH : mm".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "TYPE DATE : HH : mm");
        let draft = TypeDateDraft {
            format_text: "HH :".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "TYPE DATE : HH : :"
        );

        let cmd = shared(TypeEnvironmentCommand {
            var_name: "PATH".into(),
        });
        let draft = TypeEnvirDraft {
            var_name_text: "A : B".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "TYPE ENVIRONMENT : A : B"
        );
    }

    #[test]
    fn raw_trailing_fields_accept_lone_colon() {
        // A raw LAST field of exactly ":" used to vanish on
        // save/reload (the loader strips one trailing " :" before
        // splitting, leaving e.g. `DELETE FILE :`, which matches no
        // command) and the dialogs refused it. The writer now
        // appends a sacrificial " :" for the strip to consume, so
        // ":" — and a trailing " :" — round-trip exactly in every
        // raw last field. A lone ":" in a MIDDLE field always
        // round-tripped (`COPY FILE : : : x` re-splits to
        // from=":") and stays accepted.
        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        let draft = CopyFileDraft {
            from_text: "a.txt".into(),
            to_text: ":".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "COPY FILE : a.txt : : :"
        );
        let back = mcr::parse_commands("COPY FILE : a.txt : : :\n").unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(
            lock_command(&back[0]).unwrap().to_line(),
            "COPY FILE : a.txt : : :"
        );
        let draft = CopyFileDraft {
            from_text: ":".into(),
            to_text: "c.txt".into(),
        };
        draft.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "COPY FILE : : : c.txt"
        );
        let back = mcr::parse_commands("COPY FILE : : : c.txt\n").unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(
            lock_command(&back[0]).unwrap().to_line(),
            "COPY FILE : : : c.txt"
        );

        // OPEN FILE filename/arguments are both middle fields.
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        let draft = FileOpenDraft {
            path_text: ":".into(),
            parameters_text: ":".into(),
            ..Default::default()
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(DeleteFileCommand {
            filename: "orig".into(),
        });
        DelFileDraft {
            path_text: ":".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "DELETE FILE : : :");
        let cmd = shared(IfFileExistsCommand {
            filename: "orig".into(),
        });
        IfFileExistsDraft {
            path_text: ":".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF FILE EXISTS : : :"
        );

        // SET CLIPBOARD prompt text is the raw last field (trimmed,
        // so " : " around a lone colon stores ":").
        let cmd = shared(SetClipboardCommand::new("orig"));
        let draft = SetClipDraft {
            clip_text: "x".into(),
            prompt_for_value: true,
            prompt_text: ":".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert!(line.ends_with(" : 1 : : :"), "{line}");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        // A lone ":" is not a usable date format, so it is only
        // saveable as the untouched stored spelling; the raw
        // last field still round-trips it exactly.
        let cmd = shared(TypeDateCommand {
            format_string: ":".into(),
        });
        TypeDateDraft {
            format_text: ":".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "TYPE DATE : : :");

        let cmd = shared(TypeEnvironmentCommand {
            var_name: "PATH".into(),
        });
        TypeEnvirDraft {
            var_name_text: ":".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "TYPE ENVIRONMENT : : :"
        );
    }

    #[test]
    fn trailing_nul_last_fields_follow_round_trip_and_use() {
        // The writer shields a trailing NUL in a raw last field
        // behind a sacrificial " :" suffix, so it reloads exactly
        // instead of vanishing as line-boundary padding. The
        // non-path batch-2 fields (SET CLIPBOARD prompt, TYPE
        // DATE) therefore accept it — trim-exposed spelling
        // included — and the stored value survives save/reload.
        // The file path dialogs still refuse a NUL anywhere, not
        // for the file format but because no file can carry one
        // in its name (pinned in
        // `file_path_dialogs_reject_nul_anywhere_in_path`).
        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        for bad in ["c.txt\0", "c.txt\0 ", "\0"] {
            let draft = CopyFileDraft {
                from_text: "a.txt".into(),
                to_text: bad.into(),
            };
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "COPY FILE destination {bad:?} must be rejected"
            );
        }
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "COPY FILE : a : b");

        for bad in ["a.txt\0", "a.txt\0 ", "\0"] {
            let cmd = shared(DeleteFileCommand {
                filename: "orig".into(),
            });
            assert!(
                matches!(
                    DelFileDraft {
                        path_text: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "DELETE FILE {bad:?} must be rejected"
            );
            assert_eq!(lock_command(&cmd).unwrap().to_line(), "DELETE FILE : orig");
            let cmd = shared(IfFileExistsCommand {
                filename: "orig".into(),
            });
            assert!(
                matches!(
                    IfFileExistsDraft {
                        path_text: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "IF FILE EXISTS {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "IF FILE EXISTS : orig"
            );
        }
        // SET CLIPBOARD prompt text is the raw last field (trimmed,
        // so "abc\0 " stores the same trailing-NUL prompt); the
        // shielded writer carries it through save/reload exactly.
        let cmd = shared(SetClipboardCommand::new("orig"));
        for (entered, stored) in [("abc\0", "abc\0"), ("abc\0 ", "abc\0"), ("\0", "\0")] {
            SetClipDraft {
                clip_text: "x".into(),
                prompt_for_value: true,
                prompt_text: entered.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("SET CLIPBOARD prompt {entered:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::SetClipboard(ref f) if f.prompt_text == stored
            ));
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }
        let draft = SetClipDraft {
            clip_text: "x".into(),
            prompt_for_value: true,
            prompt_text: "a\0b".into(),
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        let cmd = shared(TypeDateCommand {
            format_string: "yyyy".into(),
        });
        for entered in ["HH\0", "HH\0 "] {
            TypeDateDraft {
                format_text: entered.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("TYPE DATE {entered:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::PlainText(ref f) if f.text == "HH\0"
            ));
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }
        // A lone NUL is a one-character format that is no standard
        // specifier, so it still rejects — as an invalid format,
        // not as unrepresentable text.
        assert!(matches!(
            TypeDateDraft {
                format_text: "\0".into()
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                focus: "format",
                ..
            })
        ));
        TypeDateDraft {
            format_text: "H\0H".into(),
        }
        .commit(&cmd)
        .unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        // TYPE ENVIRONMENT: a NUL anywhere in the name is refused,
        // not just a trailing one — it round-trips in the file, but
        // no environment variable can carry one, so the name would
        // never be found at playback.
        let cmd = shared(TypeEnvironmentCommand {
            var_name: "PATH".into(),
        });
        for bad in ["PATH\0", "\0", "PA\0TH", "PATH\0 "] {
            assert!(
                matches!(
                    TypeEnvirDraft {
                        var_name_text: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "var", .. })
                ),
                "TYPE ENVIRONMENT {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn file_path_dialogs_reject_nul_anywhere_in_path() {
        // A NUL round-trips in these raw fields, but no filesystem
        // allows one in a file name: COPY/DELETE FILE then error at
        // playback and an IF FILE EXISTS wildcard pattern carrying
        // one silently never matches. OPEN FILE and PLAY MACRO
        // already refuse it in the dialog; these three must too —
        // in either COPY FILE field, and even when the stored
        // spelling also carries padding/quotes/CR-LF that the field
        // cannot hold (the preserved-spelling loophole).
        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        for draft in [
            CopyFileDraft {
                from_text: "a\0b.txt".into(),
                to_text: "c.txt".into(),
            },
            CopyFileDraft {
                from_text: "a.txt".into(),
                to_text: "c\0d.txt".into(),
            },
            CopyFileDraft {
                from_text: "a.txt\0".into(),
                to_text: "c.txt".into(),
            },
        ] {
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "COPY FILE {draft:?} must be rejected"
            );
        }
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "COPY FILE : a : b");

        for bad in ["a\0b.txt", "\"a\0b.txt\"", " a\0b.txt ", "a\0b.txt\r\n"] {
            let cmd = shared(DeleteFileCommand {
                filename: bad.into(),
            });
            let draft = DelFileDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "DELETE FILE stored {bad:?} must be rejected untouched"
            );
            let cmd = shared(IfFileExistsCommand {
                filename: bad.into(),
            });
            let draft = IfFileExistsDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert!(
                matches!(draft.commit(&cmd), Err(DialogReject::Message(_))),
                "IF FILE EXISTS stored {bad:?} must be rejected untouched"
            );
        }
        // A wildcard pattern is no exception: the NUL can never be
        // part of a matched name.
        let cmd = shared(IfFileExistsCommand {
            filename: "orig".into(),
        });
        assert!(matches!(
            IfFileExistsDraft {
                path_text: "dir\\*\0.txt".into(),
            }
            .commit(&cmd),
            Err(DialogReject::Message(_))
        ));
        // Legal-but-unusual name characters stay accepted.
        let cmd = shared(DeleteFileCommand {
            filename: "orig".into(),
        });
        DelFileDraft {
            path_text: "a\tb.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
    }

    #[test]
    fn file_open_test_launch_uses_stored_on_invalid() {
        let cmd = shared(FileOpenCommand {
            filename: "stored.exe".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        let host = MockHost::new();
        let hooks = Edit2DialogHooks::default();
        // Invalid draft -> save fails -> STORED values launch.
        let bad = FileOpenDraft {
            path_text: String::new(),
            ..Default::default()
        };
        assert!(bad.test_launch(&cmd, &host, &hooks, &NoFocus).is_some());
        // open_file recorded with the stored filename.
        assert!(host
            .calls()
            .iter()
            .any(|c| c.name == "open_file" && c.args.contains("stored.exe")));
    }

    #[test]
    fn file_open_test_launch_failure_is_reported_not_silent() {
        // `Process.Start(file)` throws when no handler exists / the
        // target is missing; the unchecked `open_file` discarded
        // that, so Test launch silently did nothing. The failure
        // must surface through the dialog's notify hook (dialog
        // stays open), naming the path; success must not report.
        let cmd = shared(FileOpenCommand {
            filename: "stored.exe".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        let mut host = MockHost::new();
        host.open_file_checked_result = Some(Err("no handler".into()));
        let reported = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = reported.clone();
        let hooks = Edit2DialogHooks {
            notify: Some(std::rc::Rc::new(move |req| {
                sink.borrow_mut().push(req.text);
            })),
            ..Default::default()
        };
        let draft = FileOpenDraft {
            path_text: "missing.exe".into(),
            ..Default::default()
        };
        assert!(draft.test_launch(&cmd, &host, &hooks, &NoFocus).is_some());
        {
            let reported = reported.borrow();
            assert_eq!(reported.len(), 1, "launch failure must be reported");
            assert!(reported[0].contains("missing.exe"), "{reported:?}");
            assert!(reported[0].contains("no handler"), "{reported:?}");
        }
        let host = MockHost::new();
        assert!(draft.test_launch(&cmd, &host, &hooks, &NoFocus).is_some());
        assert_eq!(reported.borrow().len(), 1, "success must not report");
    }

    // -- COPY FILE -----------------------------------------------------------

    #[test]
    fn copy_file_validates_both_paths_in_order() {
        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        let mut d = CopyFileDraft {
            from_text: String::new(),
            to_text: "b".into(),
        };
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "from",
            })
        );
        d.from_text = "a".into();
        d.to_text = "  ".into();
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_PATH_MESSAGE,
                focus: "to",
            })
        );
        d.to_text = "b2".into();
        d.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "COPY FILE : a : b2");
    }

    // -- DELETE FILE ---------------------------------------------------------

    #[test]
    fn del_file_load_apply() {
        let cmd = shared(DeleteFileCommand {
            filename: "x.txt".into(),
        });
        let d = DelFileDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.path_text, "x.txt");
        (DelFileDraft {
            path_text: " y.txt ".into(), // stray padding strips
        })
        .commit(&cmd)
        .unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "DELETE FILE : y.txt");
    }

    // -- IF FILE EXISTS ------------------------------------------------------

    #[test]
    fn if_file_exists_load_apply_and_test() {
        let dir = std::env::temp_dir().join(format!("or_edit2_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("probe.tmp");
        std::fs::write(&file, b"x").unwrap();
        let path = file.to_string_lossy().to_string();

        let cmd = shared(IfFileExistsCommand {
            filename: "missing.xyz".into(),
        });
        let mut d = IfFileExistsDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.path_text, "missing.xyz");
        d.path_text = path.clone();
        let host = MockHost::new();
        let hooks = Edit2DialogHooks::default();
        assert_eq!(d.test_while_open(&cmd, &host, &hooks, &NoFocus), Some(true));
        // SaveCommand ran: command now holds the new path.
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FilePath(ref f) if f.filename == path
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn if_file_exists_test_evaluates_old_on_invalid() {
        let dir = std::env::temp_dir().join(format!("or_edit2_old_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("old.tmp");
        std::fs::write(&file, b"x").unwrap();
        let path = file.to_string_lossy().to_string();

        // Command already points at the existing file; draft is blank ->
        // SaveCommand fails -> OLD value evaluated -> still true.
        let cmd = shared(IfFileExistsCommand {
            filename: path.clone(),
        });
        let draft = IfFileExistsDraft {
            path_text: "   ".into(),
        };
        let host = MockHost::new();
        let hooks = Edit2DialogHooks::default();
        assert_eq!(
            draft.test_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(true)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn if_file_exists_rejects_new_bare_wildcard() {
        // A wildcard pattern with no directory part can never be
        // evaluated (empty directory part), so a newly entered one
        // rejects and leaves the stored command untouched instead
        // of closing the dialog on a pattern that only errors at
        // playback.
        let cmd = shared(IfFileExistsCommand {
            filename: "missing.xyz".into(),
        });
        for bare in ["*.txt", "?.tmp", "file?.txt", " \"*.txt\" "] {
            let reject = IfFileExistsDraft {
                path_text: bare.into(),
            }
            .commit(&cmd)
            .unwrap_err();
            assert!(
                matches!(
                    reject,
                    DialogReject::MessageFocused { focus: "path", .. }
                ),
                "{bare}: {reject:?}"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::FilePath(ref f) if f.filename == "missing.xyz"
            ));
        }
        // A pattern with a directory and a plain filename save fine.
        for ok in [".\\*.txt", "dir/*.txt", "plain.txt"] {
            IfFileExistsDraft {
                path_text: ok.into(),
            }
            .commit(&cmd)
            .unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::FilePath(ref f) if f.filename == ok
            ));
        }
        // An unchanged stored bare wildcard stays saveable: opening
        // an old macro and pressing OK must not trap the dialog.
        let cmd = shared(IfFileExistsCommand {
            filename: "*.txt".into(),
        });
        let d = IfFileExistsDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FilePath(ref f) if f.filename == "*.txt"
        ));
        // Changing it to another bare wildcard rejects again.
        assert!(IfFileExistsDraft {
            path_text: "*.log".into(),
        }
        .commit(&cmd)
        .is_err());
    }

    // -- window title dialogs -------------------------------------------------

    #[test]
    fn window_title_shared_fields_across_commands() {
        for cmd in [
            shared(CloseWindowCommand {
                window_caption: "Notepad".into(),
                treat_as_regex: true,
            }),
            shared(SwitchToWindowCommand {
                window_caption: "Calc".into(),
                treat_as_regex: false,
            }),
        ] {
            let d = WindowTitleDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert!(!d.window_title_text.is_empty());
        }
        // IF variants carry `window_name` internally but the same payload.
        let ifcmd = shared(IfWindowExistsCommand {
            window_name: "Firefox".into(),
            treat_as_regex: true,
        });
        let d = WindowTitleDraft::load(&*lock_command(&ifcmd).unwrap()).unwrap();
        assert_eq!(d.window_title_text, "Firefox");
        assert!(d.treat_as_regex);
    }

    #[test]
    fn window_title_apply_writes_caption_and_regex() {
        let cmd = shared(SwitchToWindowCommand {
            window_caption: "old".into(),
            treat_as_regex: false,
        });
        (WindowTitleDraft {
            window_title_text: " new ".into(),
            treat_as_regex: true,
        })
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "SWITCH TO WINDOW :  new  : 1"
        );
        // Blank rejected.
        assert_eq!(
            WindowTitleDraft {
                window_title_text: " ".into(),
                treat_as_regex: false,
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_WINDOW_TITLE_MESSAGE,
                focus: "windows",
            })
        );
    }

    #[test]
    fn regex_toggle_after_open_keeps_stored_spelling() {
        // As in the WAIT dialogs: the regex-off combo preselect
        // is case-insensitive and syncs the field text to the
        // listed spelling, so toggling regex on after open must
        // not flip the stored pattern's escape-letter case (or
        // the case-sensitive process spelling) on an untouched
        // OK. Covers the shared window-title draft, MOVE WINDOW
        // and IF PROCESS EXISTS.
        let cmd = shared(SwitchToWindowCommand {
            window_caption: "report \\d".into(),
            treat_as_regex: false,
        });
        WindowTitleDraft {
            window_title_text: "Report \\D".into(), // preselect sync
            treat_as_regex: true,                   // toggled after open
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "SWITCH TO WINDOW : report \\d : 1"
        );

        let cmd = shared(MoveWindowCommand {
            window_caption: "report \\d".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 10, 10),
        });
        MoveWndDraft {
            window_title_text: "Report \\D".into(),
            treat_as_regex: true,
            window_state: 0,
            x_text: "0".into(),
            y_text: "0".into(),
            width_text: "10".into(),
            height_text: "10".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(
            lock_command(&cmd)
                .unwrap()
                .to_line()
                .starts_with("MOVE WINDOW : report \\d : 1"),
            "{}",
            lock_command(&cmd).unwrap().to_line()
        );

        let cmd = shared(IfProcessExistsCommand {
            process_name: "notepad".into(),
            treat_as_regex: false,
        });
        IfProcessDraft {
            process_name_text: "Notepad".into(), // preselect sync
            treat_as_regex: true,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF PROCESS EXISTS : notepad : 1"
        );
    }

    #[test]
    fn caption_drafts_reject_unrepresentable_spellings() {
        // Every caption/process title escapes only " : " -> " :: "
        // on write and unescapes on load, so a literal " :: " would
        // match a different window/process after save/reload, and
        // a segment mimicking the flag ("a : : 1") resolves
        // positionally and truncates. All three title drafts
        // refuse those, leaving the command untouched;
        // representable neighbours stay accepted. (The
        // overlapping separator itself and a trailing " :" reload
        // exact now — see
        // `caption_and_open_file_separator_accepted_when_engine_exact`.)
        for bad in ["a :: b", "a : : 1"] {
            let cmd = shared(CloseWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    WindowTitleDraft {
                        window_title_text: bad.into(),
                        treat_as_regex: true,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "caption {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "CLOSE WINDOW : orig : 0"
            );

            let cmd = shared(MoveWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            });
            let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            d.window_title_text = bad.into();
            assert!(
                matches!(d.commit(&cmd), Err(DialogReject::Message(_))),
                "move caption {bad:?} must be rejected"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig : "));

            let cmd = shared(IfProcessExistsCommand {
                process_name: "orig".into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    IfProcessDraft {
                        process_name_text: bad.into(),
                        treat_as_regex: true,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "process {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "IF PROCESS EXISTS : orig : 0"
            );
        }
        for ok in [
            "a : b",
            "a ::",
            ":: b",
            ":",
            "a : :: b",
            "x{#crlf#}y",
            "a : : b",
            "foo :",
        ] {
            let cmd = shared(SwitchToWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
            });
            WindowTitleDraft {
                window_title_text: ok.into(),
                treat_as_regex: false,
            }
            .commit(&cmd)
            .unwrap();
            assert!(matches!(
                lock_command(&cmd).unwrap().edit_dialog_fields(),
                Some(EditDialogFields::WindowCaption(ref f)) if f.window_caption == ok
            ));
        }
    }

    #[test]
    fn trailing_colon_loaded_values_survive_untouched_ok() {
        // A middle field ending in " :" loads from a line ending in
        // the sacrificial " :" (following fields at their defaults)
        // and the writer re-emits that form, so the value round-trips
        // exactly. The representability rejects must not refuse an
        // untouched OK for it. For the caption and OPEN FILE
        // arguments fields the loader also returns the merged
        // colon at a non-default tail, so a sibling edit (regex
        // on, admin on) and typing the spelling fresh are exact
        // too; only the OPEN FILE filename still rejects a
        // non-default tail.
        for line in [
            "CLOSE WINDOW : Notepad : :",
            "SWITCH TO WINDOW : Notepad : :",
            "IF WINDOW EXISTS : Notepad : :",
            "IF WINDOW IN FOCUS : Notepad : :",
        ] {
            let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
            let draft = WindowTitleDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(draft.window_title_text, "Notepad :");
            draft.commit(&cmd).unwrap();
            assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
            // Switching regex on: the canonical tail's merged
            // colon is returned to the caption on reload.
            let draft = WindowTitleDraft {
                treat_as_regex: true,
                ..draft
            };
            draft.commit(&cmd).unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            assert!(line.ends_with("Notepad : : 1"), "{line}");
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        }
        // Freshly typed trailing colon is exact too.
        let cmd = shared(CloseWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
        });
        WindowTitleDraft {
            window_title_text: "Notepad :".into(),
            treat_as_regex: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "CLOSE WINDOW : Notepad : :"
        );

        let line = "IF PROCESS EXISTS : notepad : :";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let draft = IfProcessDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(draft.process_name_text, "notepad :");
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
        let draft = IfProcessDraft {
            treat_as_regex: true,
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "IF PROCESS EXISTS : notepad : : 1");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        // Arguments ending in " :": admin on is exact (the
        // merged colon is returned on reload).
        let line = "OPEN FILE : tool.exe : args : :";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let draft = FileOpenDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
        let draft = FileOpenDraft {
            run_as_admin: true,
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "OPEN FILE : tool.exe : args : : 1");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
        // Filename ending in " :": admin on still breaks the
        // sacrificial tail (no anchor before the filename).
        let line = "OPEN FILE : tool.exe : :";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let draft = FileOpenDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
        let draft = FileOpenDraft {
            run_as_admin: true,
            ..draft
        };
        assert!(matches!(draft.commit(&cmd), Err(DialogReject::Message(_))));
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);

        let line = "SET CLIPBOARD : text : :";
        let cmd = mcr::parse_commands(&format!("{line}\n")).unwrap().remove(0);
        let draft = SetClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(draft.clip_text, "text :");
        draft.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), line);
        // A changed prompt breaks the sacrificial tail, but the
        // loader returns the merged colon to the text at the
        // canonical tail too, so the sibling edit is exact.
        let draft = SetClipDraft {
            prompt_text: "Enter:".into(),
            ..draft
        };
        draft.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        assert_eq!(line, "SET CLIPBOARD : text : : 0 : Enter:");
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
    }

    #[test]
    fn caption_and_open_file_separator_accepted_when_engine_exact() {
        // The engine anchors the flag tail / OPEN FILE admin flag
        // to the last field and re-joins the caption/arguments,
        // so these spellings reload exact and must be enterable.
        // Segments mimicking the flag ("a : : 1" caption,
        // "x : 1" arguments) resolve positionally in the engine
        // and stay refused, as does " : " in the OPEN FILE
        // filename (no anchor exists before it).
        for ok in ["a : : b", "a : : appear", "foo :"] {
            let cmd = shared(CloseWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
            });
            WindowTitleDraft {
                window_title_text: ok.into(),
                treat_as_regex: true,
            }
            .commit(&cmd)
            .unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line, "{ok:?}");
        }
        let cmd = shared(CloseWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
        });
        assert!(matches!(
            WindowTitleDraft {
                window_title_text: "a : : 1".into(),
                treat_as_regex: true,
            }
            .commit(&cmd),
            Err(DialogReject::Message(_))
        ));

        // MOVE WINDOW's six-field tail anchors the same way.
        let cmd = shared(MoveWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 10, 10),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.window_title_text = "a : : b".into();
        d.treat_as_regex = true;
        d.commit(&cmd).unwrap();
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);

        for (args, admin) in [
            ("--opt : value", true),
            ("--opt : value", false),
            ("args :", true),
            ("a : b :", true),
        ] {
            let cmd = shared(FileOpenCommand {
                filename: "orig".into(),
                arguments: String::new(),
                run_as_administrator: false,
            });
            FileOpenDraft {
                path_text: "tool.exe".into(),
                parameters_text: args.into(),
                run_as_admin: admin,
            }
            .commit(&cmd)
            .unwrap();
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line, "{args:?}");
            assert!(matches!(
                fields(&back[0]),
                EditDialogFields::FileOpen(ref f)
                    if f.arguments == args && f.run_as_administrator == admin
            ));
        }
        for (path, args) in [("tool.exe", "x : 1"), ("a : b.exe", "--opt : value")] {
            let cmd = shared(FileOpenCommand {
                filename: "orig".into(),
                arguments: String::new(),
                run_as_administrator: false,
            });
            assert!(matches!(
                FileOpenDraft {
                    path_text: path.into(),
                    parameters_text: args.into(),
                    run_as_admin: true,
                }
                .commit(&cmd),
                Err(DialogReject::Message(_))
            ));
        }
    }

    #[test]
    fn caption_drafts_reject_nul_titles() {
        // A NUL round-trips save/reload (every caption is a middle
        // field, head/middle/tail alike) but no window title or
        // process name contains one, so the stored caption could
        // never match at playback. All three title drafts refuse
        // it in either mode, leaving the command untouched.
        for bad in ["\0orig", "or\0ig", "orig\0", "\0"] {
            for regex in [false, true] {
                let cmd = shared(CloseWindowCommand {
                    window_caption: "orig".into(),
                    treat_as_regex: false,
                });
                assert!(
                    matches!(
                        WindowTitleDraft {
                            window_title_text: bad.into(),
                            treat_as_regex: regex,
                        }
                        .commit(&cmd),
                        Err(DialogReject::Message(_))
                    ),
                    "caption {bad:?} regex={regex} must be rejected"
                );
                assert_eq!(
                    lock_command(&cmd).unwrap().to_line(),
                    "CLOSE WINDOW : orig : 0"
                );

                let cmd = shared(MoveWindowCommand {
                    window_caption: "orig".into(),
                    treat_as_regex: false,
                    state: 0,
                    rect: Rect::new(0, 0, 10, 10),
                });
                let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
                d.window_title_text = bad.into();
                d.treat_as_regex = regex;
                assert!(
                    matches!(d.commit(&cmd), Err(DialogReject::Message(_))),
                    "move caption {bad:?} regex={regex} must be rejected"
                );
                assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig : "));

                let cmd = shared(IfProcessExistsCommand {
                    process_name: "orig".into(),
                    treat_as_regex: false,
                });
                assert!(
                    matches!(
                        IfProcessDraft {
                            process_name_text: bad.into(),
                            treat_as_regex: regex,
                        }
                        .commit(&cmd),
                        Err(DialogReject::Message(_))
                    ),
                    "process {bad:?} regex={regex} must be rejected"
                );
                assert_eq!(
                    lock_command(&cmd).unwrap().to_line(),
                    "IF PROCESS EXISTS : orig : 0"
                );
            }
        }
    }

    #[test]
    fn caption_drafts_reject_stored_nul_on_untouched_ok() {
        // A stored NUL caption/name (hand-edited file) must not
        // survive an untouched OK silently: it can never match
        // at playback. The line-break spelling matters: a
        // stored value carrying both CRLF and a NUL normalises
        // differently from its stored form, so it counted as
        // "preserved" and skipped the gated representability
        // check that carried the NUL refusal (and the
        // line-break refusal with it).
        for (stored, field) in [
            ("My App\0", "My App\0"),
            ("My\r\nApp\0", "My App\0"),
            ("My\nApp\0", "My App\0"),
        ] {
            let cmd = shared(CloseWindowCommand {
                window_caption: stored.into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    WindowTitleDraft {
                        window_title_text: field.into(),
                        treat_as_regex: false,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "stored caption {stored:?} must be rejected"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(stored));

            let cmd = shared(MoveWindowCommand {
                window_caption: stored.into(),
                treat_as_regex: false,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            });
            let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            d.window_title_text = field.into();
            d.x_text = "5".into(); // other-field edit
            assert!(
                matches!(d.commit(&cmd), Err(DialogReject::Message(_))),
                "stored move caption {stored:?} must be rejected"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(stored));

            let cmd = shared(IfProcessExistsCommand {
                process_name: stored.into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    IfProcessDraft {
                        process_name_text: field.into(),
                        treat_as_regex: false,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "stored process {stored:?} must be rejected"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(stored));
        }
    }

    #[test]
    fn caption_drafts_accept_regex_nul_alternation() {
        // A regex with a NUL-free top-level alternation branch
        // can match through that branch (like the escape
        // spelling), so all three title drafts accept it —
        // including on an untouched OK of a stored pattern.
        // The same caption without regex mode, and a regex
        // whose every branch carries the NUL, stay refused.
        let cmd = shared(CloseWindowCommand {
            window_caption: "Notepad|\0x".into(),
            treat_as_regex: true,
        });
        assert!(WindowTitleDraft {
            window_title_text: "Notepad|\0x".into(),
            treat_as_regex: true,
        }
        .commit(&cmd)
        .is_ok());
        assert!(lock_command(&cmd)
            .unwrap()
            .to_line()
            .contains("Notepad|\0x"));

        let cmd = shared(MoveWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 10, 10),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.window_title_text = "Notepad|\0x".into();
        d.treat_as_regex = true;
        assert!(d.commit(&cmd).is_ok());

        let cmd = shared(IfProcessExistsCommand {
            process_name: "orig".into(),
            treat_as_regex: false,
        });
        assert!(IfProcessDraft {
            process_name_text: "notepad|\0x".into(),
            treat_as_regex: true,
        }
        .commit(&cmd)
        .is_ok());

        for (caption, regex) in [("Notepad|\0x", false), ("a\0|b\0", true)] {
            let cmd = shared(CloseWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    WindowTitleDraft {
                        window_title_text: caption.into(),
                        treat_as_regex: regex,
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "caption {caption:?} regex={regex} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "CLOSE WINDOW : orig : 0"
            );
        }
    }

    #[test]
    fn caption_drafts_reject_line_break_titles() {
        // A title picked from the combo can contain a real line
        // break, which the line-based macro file cannot store:
        // `single_line_text` silently rewrote it to a space, so
        // the stored pattern could match (and for CLOSE WINDOW,
        // close) a different window than the one picked. Reject
        // it in both caption drafts, leaving the command
        // untouched; the pasted-CRLF artefact (`\r` + the space
        // the editor substituted for `\n`) still collapses. A
        // lone `\r` is a line break too: a picked title carrying
        // one (the loader and playback honour an interior `\r`
        // verbatim) was silently stored with the `\r` stripped,
        // matching a different window than the one picked.
        for bad in ["a\nb", "a\r\nb", "title\n", "a\rb", "title\r", "\rtitle"] {
            let cmd = shared(CloseWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    WindowTitleDraft {
                        window_title_text: bad.into(),
                        treat_as_regex: false,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "windows",
                        ..
                    })
                ),
                "caption {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "CLOSE WINDOW : orig : 0"
            );

            let cmd = shared(MoveWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            });
            let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            d.window_title_text = bad.into();
            assert!(
                matches!(
                    d.commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "windows",
                        ..
                    })
                ),
                "move caption {bad:?} must be rejected"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig : "));
        }
        // Paste artefact and the regex spelling of a line break
        // stay accepted.
        let cmd = shared(SwitchToWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
        });
        WindowTitleDraft {
            window_title_text: "My\r App".into(),
            treat_as_regex: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "SWITCH TO WINDOW : My App : 0"
        );
        WindowTitleDraft {
            window_title_text: r"a\sb".into(),
            treat_as_regex: true,
        }
        .commit(&cmd)
        .unwrap();

        // A stored caption already carrying a lone `\r` (loaded
        // from disk, where playback honours it) stays verbatim
        // on an untouched OK — only introducing one rejects.
        let cmd = shared(CloseWindowCommand {
            window_caption: "My\rApp".into(),
            treat_as_regex: false,
        });
        let d = WindowTitleDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "CLOSE WINDOW : My\rApp : 0"
        );
    }

    #[test]
    fn if_process_draft_rejects_line_break_names() {
        // Same line-break rule as the caption drafts, for the
        // process-name combo: a picked name carrying `\n` or a
        // lone `\r` was silently stored with the break rewritten
        // to a space / stripped, so the IF tested a different
        // process than the one picked. The pasted-CRLF artefact
        // still collapses and a stored lone-`\r` name stays
        // verbatim on an untouched OK.
        for bad in ["a\nb", "a\r\nb", "name\n", "a\rb", "name\r", "\rname"] {
            let cmd = shared(IfProcessExistsCommand {
                process_name: "orig".into(),
                treat_as_regex: false,
            });
            assert!(
                matches!(
                    IfProcessDraft {
                        process_name_text: bad.into(),
                        treat_as_regex: false,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "processes",
                        ..
                    })
                ),
                "process {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "IF PROCESS EXISTS : orig : 0"
            );
        }
        let cmd = shared(IfProcessExistsCommand {
            process_name: "orig".into(),
            treat_as_regex: false,
        });
        IfProcessDraft {
            process_name_text: "note\r pad".into(),
            treat_as_regex: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF PROCESS EXISTS : note pad : 0"
        );

        let cmd = shared(IfProcessExistsCommand {
            process_name: "note\rpad".into(),
            treat_as_regex: false,
        });
        let d = IfProcessDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF PROCESS EXISTS : note\rpad : 0"
        );
    }

    #[test]
    fn path_drafts_reject_line_break_paths() {
        // A file picked in the browse dialog can carry a real line
        // break in its name (legal on Unix), which the line-based
        // macro file cannot store: `single_line_text` silently
        // rewrote `\n` to a space and stripped a lone `\r`, so the
        // stored command opened / copied / deleted / tested a
        // different file than the one picked. Reject it in every
        // path draft, leaving the command untouched; the
        // pasted-CRLF artefact (`\r` + the space the editor
        // substituted for `\n`) still collapses, and a stored
        // line-break path stays verbatim on an untouched OK.
        for bad in ["a\nb.txt", "a\r\nb.txt", "a\rb.txt", "name\r", "\rname.txt"] {
            let cmd = shared(FileOpenCommand {
                filename: "orig".into(),
                arguments: String::new(),
                run_as_administrator: false,
            });
            assert!(
                matches!(
                    FileOpenDraft {
                        path_text: bad.into(),
                        parameters_text: String::new(),
                        run_as_admin: false,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "path", .. })
                ),
                "open path {bad:?} must be rejected"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig"));

            for (from_text, to_text, focus) in [
                (bad.to_string(), "to.txt".to_string(), "from"),
                ("from.txt".to_string(), bad.to_string(), "to"),
            ] {
                let cmd = shared(CopyFileCommand {
                    from_filename: "orig-from".into(),
                    to_filename: "orig-to".into(),
                });
                assert!(
                    matches!(
                        CopyFileDraft { from_text, to_text }.commit(&cmd),
                        Err(DialogReject::MessageFocused { focus: f, .. }) if f == focus
                    ),
                    "copy path {bad:?} must be rejected"
                );
                assert_eq!(
                    lock_command(&cmd).unwrap().to_line(),
                    "COPY FILE : orig-from : orig-to"
                );
            }

            let cmd = shared(DeleteFileCommand {
                filename: "orig".into(),
            });
            assert!(
                matches!(
                    DelFileDraft {
                        path_text: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "path", .. })
                ),
                "delete path {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "DELETE FILE : orig"
            );

            let cmd = shared(IfFileExistsCommand {
                filename: "orig".into(),
            });
            assert!(
                matches!(
                    IfFileExistsDraft {
                        path_text: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused { focus: "path", .. })
                ),
                "if-file path {bad:?} must be rejected"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "IF FILE EXISTS : orig"
            );
        }
        // Paste artefact still collapses to the one space.
        let cmd = shared(DeleteFileCommand {
            filename: "orig".into(),
        });
        DelFileDraft {
            path_text: "my\r file.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "DELETE FILE : my file.txt"
        );
        // A stored line-break path stays verbatim on an untouched
        // OK (the form hands an LF back as a space, CR kept) —
        // only introducing one rejects.
        for stored in ["dir/my\rfile.txt", "dir/my\r\nfile.txt"] {
            let cmd = shared(DeleteFileCommand {
                filename: stored.into(),
            });
            DelFileDraft {
                path_text: stored.replace('\n', " "),
            }
            .commit(&cmd)
            .unwrap();
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                format!("DELETE FILE : {stored}")
            );
        }
    }

    #[test]
    fn single_line_fields_reject_line_breaks() {
        // The remaining single-line fields silently mangled a real
        // line break the same way the path/caption fields did:
        // `single_line_text` rewrote `\n` to a space and stripped a
        // lone `\r`, so OPEN FILE stored different parameters than
        // entered (`--opt\rvalue` launched with `--optvalue`), the
        // SET CLIPBOARD prompt joined its words, and a TYPE DATE
        // format lost the break. Reject a freshly entered break in
        // each, leaving the command untouched; the pasted-CRLF
        // artefact (`\r` + the space substituted for `\n`) still
        // collapses, a stored break stays verbatim on an untouched
        // OK, and a break the dialog's trim removes anyway (the
        // prompt/format ends) stays accepted like other padding.
        for bad in ["--opt\rvalue", "--opt\nvalue", "--opt\r\nvalue", "--flag\r"] {
            let cmd = shared(FileOpenCommand {
                filename: "orig".into(),
                arguments: "--orig".into(),
                run_as_administrator: false,
            });
            assert!(
                matches!(
                    FileOpenDraft {
                        path_text: "orig".into(),
                        parameters_text: bad.into(),
                        run_as_admin: false,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "parameters",
                        ..
                    })
                ),
                "open parameters {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::FileOpen(ref f) if f.arguments == "--orig"
            ));
        }
        for bad in ["Enter\rvalue:", "Enter\nvalue:", "Enter\r\nvalue:"] {
            let cmd = shared(SetClipboardCommand::new("old"));
            assert!(
                matches!(
                    SetClipDraft {
                        clip_text: String::new(),
                        prompt_for_value: true,
                        prompt_text: bad.into(),
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "prompt",
                        ..
                    })
                ),
                "clipboard prompt {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::SetClipboard(ref f)
                    if f.prompt_text == "Please enter the text to store in clipboard:"
            ));
        }
        for bad in ["yyyy\rMM", "yyyy\nMM", "yyyy\r\nMM"] {
            let cmd = shared(TypeDateCommand::default());
            assert!(
                matches!(
                    TypeDateDraft {
                        format_text: bad.into()
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "format",
                        ..
                    })
                ),
                "date format {bad:?} must be rejected"
            );
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::PlainText(ref f) if f.text == "MM/dd/yyyy hh:mm:ss"
            ));
        }
        // Paste artefact still collapses to the one space.
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        FileOpenDraft {
            path_text: "orig".into(),
            parameters_text: "--opt\r value".into(),
            run_as_admin: false,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f) if f.arguments == "--opt value"
        ));
        // A break at a trimmed field's end is padding the dialog
        // already removes, like a trailing space.
        let cmd = shared(TypeDateCommand::default());
        TypeDateDraft {
            format_text: "yyyy-MM-dd\r".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "yyyy-MM-dd"
        ));
        // Stored breaks stay verbatim on an untouched OK (the form
        // hands an LF back as a space, CR kept).
        let cmd = shared(FileOpenCommand {
            filename: "orig".into(),
            arguments: "--opt\r\nvalue".into(),
            run_as_administrator: false,
        });
        FileOpenDraft {
            path_text: "orig".into(),
            parameters_text: "--opt\r value".into(),
            run_as_admin: true,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f)
                if f.arguments == "--opt\r\nvalue" && f.run_as_administrator
        ));
        let mut clip = SetClipboardCommand::new("old");
        clip.prompt_text = "Enter\rvalue:".into();
        let cmd = shared(clip);
        SetClipDraft {
            clip_text: String::new(),
            prompt_for_value: true,
            prompt_text: "Enter\rvalue:".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::SetClipboard(ref f) if f.prompt_text == "Enter\rvalue:"
        ));
        let cmd = shared(TypeDateCommand {
            format_string: "yyyy\rMM".into(),
        });
        TypeDateDraft {
            format_text: "yyyy\rMM".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "yyyy\rMM"
        ));
    }

    #[test]
    fn window_caption_drafts_reject_ignorable_only_titles() {
        // Playback treats a caption of only collation-ignorable
        // chars (soft hyphen, zero-width space, BOM/word joiner —
        // paste artefacts) as blank: CLOSE/SWITCH/MOVE error and
        // the IF commands match nothing, like the WAIT FOR WINDOW
        // dialog already rejects. The trim check let it save, so
        // the macro carried an invisible caption that never acts
        // on the named window. Reject it at edit time in both
        // caption drafts, leaving the command untouched —
        // including when a pasted CR rides along (normalisation
        // strips it). Real captions with ignorables around them
        // stay saveable.
        for blank in ["\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}", "\u{AD}\r"] {
            for cmd in [
                shared(CloseWindowCommand {
                    window_caption: "orig".into(),
                    treat_as_regex: false,
                }),
                shared(SwitchToWindowCommand {
                    window_caption: "orig".into(),
                    treat_as_regex: false,
                }),
                shared(IfWindowExistsCommand {
                    window_name: "orig".into(),
                    treat_as_regex: false,
                }),
                shared(IfWindowInFocusCommand {
                    window_name: "orig".into(),
                    treat_as_regex: false,
                }),
            ] {
                assert_eq!(
                    WindowTitleDraft {
                        window_title_text: blank.into(),
                        treat_as_regex: true,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        text: INVALID_WINDOW_TITLE_MESSAGE,
                        focus: "windows",
                    }),
                    "caption {blank:?}"
                );
                assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig : "));
            }

            let cmd = shared(MoveWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
                state: 0,
                rect: Rect::new(0, 0, 10, 10),
            });
            let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            d.window_title_text = blank.into();
            assert_eq!(
                d.commit(&cmd),
                Err(DialogReject::MessageFocused {
                    text: INVALID_WINDOW_TITLE_MESSAGE,
                    focus: "windows",
                }),
                "move caption {blank:?}"
            );
            assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig : "));
        }
        for ok in ["Notepad", " \u{AD}Notepad\u{200B} ", "*", ".*"] {
            let cmd = shared(CloseWindowCommand {
                window_caption: "orig".into(),
                treat_as_regex: false,
            });
            WindowTitleDraft {
                window_title_text: ok.into(),
                treat_as_regex: false,
            }
            .commit(&cmd)
            .unwrap();
        }
    }

    #[test]
    fn caption_and_process_regex_must_be_matchable_when_changed() {
        // CLOSE/SWITCH/IF WINDOW/MOVE and IF PROCESS share the WAIT
        // dialogs' hole: an invalid regex saved fine and then never
        // matched at playback. Reject the change, keep the stored
        // command; an unchanged stored pattern still passes.
        let cmd = shared(CloseWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
        });
        assert!(matches!(
            WindowTitleDraft {
                window_title_text: "[".into(),
                treat_as_regex: true,
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                focus: "windows",
                ..
            })
        ));
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "CLOSE WINDOW : orig : 0"
        );

        let cmd = shared(MoveWindowCommand {
            window_caption: "orig".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 10, 10),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.window_title_text = "(".into();
        d.treat_as_regex = true;
        assert!(matches!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                focus: "windows",
                ..
            })
        ));
        assert!(lock_command(&cmd).unwrap().to_line().contains(" : orig : "));

        let cmd = shared(IfProcessExistsCommand {
            process_name: "[".into(),
            treat_as_regex: true,
        });
        // Unchanged stored pattern: no trap.
        let d = IfProcessDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.commit(&cmd).unwrap();
        // Editing it to another invalid pattern rejects.
        let mut d = d.clone();
        d.process_name_text = "foo(".into();
        assert!(matches!(
            d.commit(&cmd),
            Err(DialogReject::MessageFocused {
                focus: "processes",
                ..
            })
        ));
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "IF PROCESS EXISTS : [ : 1"
        );
    }

    #[test]
    fn if_window_exists_test_uses_host() {
        let cmd = shared(IfWindowExistsCommand {
            window_name: "TestWnd".into(),
            treat_as_regex: false,
        });
        let mut host = MockHost::new();
        host.window_exists_result = true;
        let hooks = Edit2DialogHooks::default();
        let d = WindowTitleDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(
            d.test_if_window_exists_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(true)
        );
        host.window_exists_result = false;
        assert_eq!(
            d.test_if_window_exists_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(false)
        );
    }

    #[test]
    fn if_wnd_in_focus_test_uses_foreground_title() {
        let cmd = shared(IfWindowInFocusCommand {
            window_name: "Focused".into(),
            treat_as_regex: false,
        });
        let mut host = MockHost::new();
        host.foreground_title = Some("Focused - Editor".into());
        let hooks = Edit2DialogHooks::default();
        let d = WindowTitleDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        // `Ext.Like` is UNANCHORED: "Focused" substring-matches
        // "Focused - Editor" -> true even without wildcards.
        assert_eq!(
            d.test_if_wnd_in_focus_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(true)
        );
        // A non-matching caption -> false; "*" still works as wildcard.
        let mut d2 = d.clone();
        d2.window_title_text = "NoSuchWindow".into();
        assert_eq!(
            d2.test_if_wnd_in_focus_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(false)
        );
        d2.window_title_text = "Focused*".into();
        assert_eq!(
            d2.test_if_wnd_in_focus_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(true)
        );
    }

    // -- MOVE WINDOW ------------------------------------------------------------

    #[test]
    fn move_wnd_state_mapping_roundtrip() {
        // stored 2 (max) -> dialog 0; stored 0 (normal) -> dialog 2.
        assert_eq!(stored_state_to_dialog(2), 0);
        assert_eq!(stored_state_to_dialog(1), 1);
        assert_eq!(stored_state_to_dialog(0), 2);
        // Out-of-range stored state shows no selection, not Normal.
        assert_eq!(stored_state_to_dialog(9), -1);
        assert_eq!(dialog_state_to_stored(0), 2);
        assert_eq!(dialog_state_to_stored(1), 1);
        assert_eq!(dialog_state_to_stored(2), 0);
    }

    #[test]
    fn move_wnd_out_of_range_state_survives_untouched_ok() {
        // A stored state outside 0..=2 names no radio. Showing it
        // as Normal and writing Normal back on an untouched OK
        // turned the unknown value into a real move/resize and
        // lost it with no undo entry. It shows no selection
        // instead, an untouched (or caption-only) OK keeps the
        // stored value and rect verbatim, and picking a radio
        // writes exactly that state.
        for stored in [9, 3, -1, i32::MIN, i32::MAX] {
            let cmd = shared(MoveWindowCommand {
                window_caption: "w".into(),
                treat_as_regex: false,
                state: stored,
                rect: Rect::new(10, 20, 110, 120),
            });
            let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(d.window_state, -1, "stored {stored}");
            d.window_title_text = "renamed".into();
            d.commit(&cmd).unwrap();
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::MoveWindow(ref f)
                        if f.state == stored && f.rect == Rect::new(10, 20, 110, 120)
                ),
                "stored {stored} must survive an untouched OK"
            );
        }
        // Picking a radio opts back into writing that state.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 9,
            rect: Rect::new(10, 20, 110, 120),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.window_state = 1; // minimize radio
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f) if f.state == 1
        ));
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: -5,
            rect: Rect::new(10, 20, 110, 120),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.window_state = 2; // normal radio
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f) if f.state == 0
        ));
    }

    #[test]
    fn move_wnd_load_apply_rect_and_state() {
        let cmd = shared(MoveWindowCommand {
            window_caption: "Notepad".into(),
            treat_as_regex: false,
            state: 2,                          // stored maximized
            rect: Rect::new(10, 20, 110, 120), // l,t,r,b -> 100x100
        });
        let d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.window_state, 0); // maximize radio
        assert_eq!(d.x_text, "10");
        assert_eq!(d.y_text, "20");
        assert_eq!(d.width_text, "100");
        assert_eq!(d.height_text, "100");

        let mut d2 = d.clone();
        d2.window_state = 2; // normal
        d2.x_text = "5".into();
        d2.width_text = "50".into();
        d2.commit(&cmd).unwrap();
        let c = lock_command(&cmd).unwrap();
        // state_code(): stored 0 -> file 0 (Normal).
        assert_eq!(
            c.to_line(),
            "MOVE WINDOW : Notepad : 0 : 0 : 5 : 20 : 50 : 100"
        );
    }

    #[test]
    fn move_wnd_rejects_zero_size_only_when_normal() {
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 10, 10),
        });
        let mut d = MoveWndDraft {
            window_title_text: "w".into(),
            window_state: 2, // normal
            x_text: "0".into(),
            y_text: "0".into(),
            width_text: "0".into(),
            height_text: "10".into(),
            ..Default::default()
        };
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::Message(INVALID_SIZE_MESSAGE))
        );
        // Maximized: zero size is fine (C# only checks rbNormal).
        d.window_state = 0;
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f) if f.state == 2
        ));
    }

    #[test]
    fn move_wnd_keeps_stored_non_positive_size_on_untouched_ok() {
        // The loader carries a hand-edited non-positive size
        // verbatim and playback clamps it up to 1, but the dialog
        // read-back clamped it to 0 and the Normal zero-size check
        // rejected an untouched OK (or a caption-only edit),
        // trapping the command until the user invented a size.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0, // stored Normal
            rect: Rect::new(10, 20, 10, 15), // width 0, height -5
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.width_text, "0");
        assert_eq!(d.height_text, "-5");
        d.window_title_text = "renamed".into();
        d.commit(&cmd).unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "MOVE WINDOW : renamed : 0 : 0 : 10 : 20 : 0 : -5"
        );

        // Editing the size to zero still rejects, and switching a
        // stored Maximize with a zero size to Normal still
        // requires a real size.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 10, 10),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.width_text = "0".into();
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::Message(INVALID_SIZE_MESSAGE))
        );

        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 2, // stored maximized
            rect: Rect::new(10, 20, 5, 120), // width -5, fields disabled
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        // Untouched Maximize OK keeps the stored size verbatim
        // instead of clamping the disabled field to 0.
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(10, 20, 5, 120) && f.state == 2
        ));
        d.window_state = 2; // switch to Normal
        assert_eq!(
            d.commit(&cmd),
            Err(DialogReject::Message(INVALID_SIZE_MESSAGE))
        );
    }

    #[test]
    fn move_wnd_out_of_range_rect_survives_untouched_ok() {
        // A hand-edited file can store a rect past the dialog's
        // field bounds; playback clamps it when applying, but the
        // stored values round-trip verbatim. An untouched OK (or a
        // caption-only edit, or OK while Maximize disables the
        // fields) must not rewrite them to the bounds: that
        // changes the serialized line, so the document reads dirty
        // after a no-op edit and the original values are lost
        // with no undo entry for a plain edit. Editing a field
        // opts that field back into parse-and-clamp while its
        // untouched siblings keep their stored values.
        for state in [0, 2] {
            // Stored Normal, then stored maximized (fields disabled).
            let cmd = shared(MoveWindowCommand {
                window_caption: "w".into(),
                treat_as_regex: false,
                state,
                rect: Rect::new(200_000, -200_000, 400_000, 0),
            });
            let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(d.x_text, "200000");
            assert_eq!(d.width_text, "200000");
            assert_eq!(d.height_text, "200000");
            d.window_title_text = "renamed".into();
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::MoveWindow(ref f)
                    if f.rect == Rect::new(200_000, -200_000, 400_000, 0)
                        && f.state == state
            ));
        }

        // Editing one field clamps only that field.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(200_000, -200_000, 400_000, 0),
        });
        let mut d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.x_text = "300000".into();
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(100_000, -200_000, 300_000, 0)
        ));
    }

    #[test]
    fn move_wnd_ignores_garbage_rect_when_maximized() {
        // Audit E4: rect fields disabled unless Normal — garbage
        // keeps the stored rect instead of trapping OK; Normal with
        // the same garbage still rejects.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(5, 20, 55, 120),
        });
        let mut d = MoveWndDraft {
            window_title_text: "w".into(),
            window_state: 0, // maximize
            x_text: "abc".into(),
            y_text: "".into(),
            width_text: "x".into(),
            height_text: "y".into(),
            ..Default::default()
        };
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f) if f.rect == Rect::new(5, 20, 55, 120)
        ));
        d.window_state = 2; // normal
        assert!(matches!(
            d.commit(&cmd),
            Err(DialogReject::InvalidNumber(_))
        ));
    }

    #[test]
    fn move_wnd_clamps_and_truncates_numbers() {
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::EMPTY,
        });
        (MoveWndDraft {
            window_title_text: "w".into(),
            window_state: 2,
            x_text: "-100001".into(),  // clamps to -100000
            y_text: "999999".into(),   // clamps to 100000
            width_text: "10.9".into(), // truncates to 10
            height_text: "20".into(),
            ..Default::default()
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(-100000, 100000, -99990, 100020)
        ));
    }

    #[test]
    fn move_wnd_extreme_stored_rect_survives_untouched_ok() {
        // A hand-edited file can store i32 extremes. An untouched
        // Normal OK keeps the stored rect verbatim (playback
        // clamps when applying); Maximize with unparseable
        // (disabled) fields does the same, without overflowing
        // the edge arithmetic.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            // Width wraps to 1, height is 50000.
            rect: Rect::new(i32::MAX, i32::MIN, i32::MIN, i32::MIN + 50_000),
        });
        let d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.x_text, i32::MAX.to_string());
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(i32::MAX, i32::MIN, i32::MIN, i32::MIN + 50_000)
        ));

        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 2, // stored maximized
            rect: Rect::new(i32::MAX, i32::MAX, i32::MIN, i32::MIN),
        });
        (MoveWndDraft {
            window_title_text: "w".into(),
            window_state: 0, // maximize radio
            x_text: "abc".into(),
            y_text: "".into(),
            width_text: "x".into(),
            height_text: "y".into(),
            ..Default::default()
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(i32::MAX, i32::MAX, i32::MIN, i32::MIN)
        ));
    }

    #[test]
    fn move_wnd_maximized_load_commit_keeps_extreme_rect() {
        // A stored rect past the ±100000 dialog bound loads
        // verbatim into the draft, and an untouched OK keeps it
        // verbatim even when Maximize leaves the fields disabled
        // (the .slint spins leave out-of-range text untouched for
        // the OK parser). Playback clamps identically when
        // applying, so preserving the stored rect changes no
        // applied position — it only avoids a dirty no-op edit.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 2, // stored maximized
            rect: Rect::new(200_000, -200_000, 400_000, 0),
        });
        let d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.x_text, "200000");
        assert_eq!(d.width_text, "200000");
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(200_000, -200_000, 400_000, 0) && f.state == 2
        ));

        // A typed number past the decimal parser's range is not a
        // clamp candidate: Normal rejects it as invalid, Maximize
        // (fields disabled) keeps the stored component (audit E4).
        let huge = "9".repeat(30);
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(5, 20, 55, 120),
        });
        let mut d = MoveWndDraft {
            window_title_text: "w".into(),
            window_state: 2, // normal
            x_text: huge.clone(),
            y_text: "20".into(),
            width_text: "50".into(),
            height_text: "100".into(),
            ..Default::default()
        };
        assert!(matches!(
            d.commit(&cmd),
            Err(DialogReject::InvalidNumber(_))
        ));
        d.window_state = 0; // maximize
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f)
                if f.rect == Rect::new(5, 20, 55, 120)
        ));
    }

    #[test]
    fn move_wnd_get_size_text_truncates_at_45() {
        let long = "a".repeat(60);
        let t = move_wnd_get_size_text(&long);
        assert_eq!(t, format!("Get current size from \"{}\"", "a".repeat(45)));
        // A 45-char cut inside a grapheme cluster drops it whole
        // instead of showing half a flag pair on the button.
        let split = format!("{}\u{1f1fb}\u{1f1f3}tail", "a".repeat(44));
        assert_eq!(
            move_wnd_get_size_text(&split),
            format!("Get current size from \"{}\"", "a".repeat(44))
        );
    }

    #[test]
    fn move_wnd_probe_maps_state_and_rect() {
        // Stored max (2) -> maximize radio; rect NOT applied (C# early
        // return before LoadTextboxesFromRect).
        let p = move_wnd_probe(2, Rect::new(1, 2, 11, 22));
        assert_eq!(p.window_state, 0);
        let mut d = MoveWndDraft {
            x_text: "keep".into(),
            ..Default::default()
        };
        d.apply_window_probe(p);
        assert_eq!(d.window_state, 0);
        assert_eq!(d.x_text, "keep");
        // Stored normal (0) -> normal radio; rect applied as X/Y/W/H.
        let p = move_wnd_probe(0, Rect::new(1, 2, 11, 22));
        assert_eq!(p.window_state, 2);
        d.apply_window_probe(p);
        assert_eq!(d.x_text, "1");
        assert_eq!(d.y_text, "2");
        assert_eq!(d.width_text, "10");
        assert_eq!(d.height_text, "20");
    }

    // -- IF PROCESS EXISTS -------------------------------------------------------

    #[test]
    fn if_process_load_apply_and_test() {
        let cmd = shared(IfProcessExistsCommand {
            process_name: "old".into(),
            treat_as_regex: false,
        });
        let d = IfProcessDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.process_name_text, "old");

        // to_line emits the regex flag so it survives save->load.
        let mut d2 = d.clone();
        d2.process_name_text = "note*".into();
        d2.treat_as_regex = true;
        d2.commit(&cmd).unwrap();
        let c = lock_command(&cmd).unwrap();
        assert_eq!(c.to_line(), "IF PROCESS EXISTS : note* : 1");
        assert!(matches!(
            c.edit_dialog_fields(),
            Some(EditDialogFields::ProcessName(ref f)) if f.treat_as_regex
        ));
        drop(c);

        let mut host = MockHost::new();
        host.process_exists_result = true;
        let hooks = Edit2DialogHooks::default();
        assert_eq!(
            d2.test_while_open(&cmd, &host, &hooks, &NoFocus),
            Some(true)
        );
    }

    #[test]
    fn if_dialogs_reject_blank_caption_and_process_name() {
        // OK must never store a blank caption/name for the IF
        // commands: a blank window caption would otherwise match
        // any foreground window at playback. The shared
        // WindowTitleDraft blank reject is pinned above via
        // SWITCH TO WINDOW; pin the IF WINDOW IN FOCUS and
        // IF PROCESS EXISTS cells too, leaving the stored command
        // untouched.
        for blank in ["", "   ", "\t"] {
            let cmd = shared(IfWindowInFocusCommand {
                window_name: "orig".into(),
                treat_as_regex: false,
            });
            assert_eq!(
                WindowTitleDraft {
                    window_title_text: blank.into(),
                    treat_as_regex: true,
                }
                .commit(&cmd),
                Err(DialogReject::MessageFocused {
                    text: INVALID_WINDOW_TITLE_MESSAGE,
                    focus: "windows",
                }),
                "caption {blank:?}"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "IF WINDOW IN FOCUS : orig : 0"
            );

            let cmd = shared(IfProcessExistsCommand {
                process_name: "orig".into(),
                treat_as_regex: false,
            });
            assert_eq!(
                IfProcessDraft {
                    process_name_text: blank.into(),
                    treat_as_regex: true,
                }
                .commit(&cmd),
                Err(DialogReject::MessageFocused {
                    text: INVALID_PROCESS_NAME_MESSAGE,
                    focus: "processes",
                }),
                "process name {blank:?}"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "IF PROCESS EXISTS : orig : 0"
            );
        }
        // Process names that are blank only under the engine
        // playback guard's definition — ".exe" alone (the matcher
        // strips it to the empty pattern), ignorable-only paste
        // artefacts a plain trim misses — are rejected too, in
        // both regex modes, like WAIT FOR PROCESS: playback
        // matches nothing for them, so saving one would store a
        // condition that can never be true.
        for blank in [
            ".exe",
            "..exe",
            ".e\u{AD}xe",
            ".exe\u{AD}",
            "\u{AD}",
            " \u{200B} ",
        ] {
            for treat_as_regex in [false, true] {
                let cmd = shared(IfProcessExistsCommand {
                    process_name: "orig".into(),
                    treat_as_regex: false,
                });
                assert_eq!(
                    IfProcessDraft {
                        process_name_text: blank.into(),
                        treat_as_regex,
                    }
                    .commit(&cmd),
                    Err(DialogReject::MessageFocused {
                        text: INVALID_PROCESS_NAME_MESSAGE,
                        focus: "processes",
                    }),
                    "process name {blank:?} regex={treat_as_regex}"
                );
                assert_eq!(
                    lock_command(&cmd).unwrap().to_line(),
                    "IF PROCESS EXISTS : orig : 0"
                );
            }
        }
        // Controls: real names and explicit match-any spellings
        // stay saveable.
        for ok in ["foo.exe", ".foo.exe", "*", ".*"] {
            let cmd = shared(IfProcessExistsCommand {
                process_name: "orig".into(),
                treat_as_regex: false,
            });
            IfProcessDraft {
                process_name_text: ok.into(),
                treat_as_regex: false,
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("process name {ok:?} must save: {e:?}"));
        }
    }

    // -- SET CLIPBOARD -----------------------------------------------------------

    #[test]
    fn set_clip_trims_and_prompt_clears_text() {
        let cmd = shared(SetClipboardCommand::new("old"));
        // Explicit text, trimmed on save.
        (SetClipDraft {
            clip_text: "  hello  ".into(),
            prompt_for_value: false,
            prompt_text: String::new(),
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::SetClipboard(ref f)
                if f.text == "hello" && !f.prompt_for_value
        ));
        // Prompt mode: empty clip text allowed; enabling clears Text.
        (SetClipDraft {
            clip_text: String::new(),
            prompt_for_value: true,
            prompt_text: "  Enter:  ".into(),
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::SetClipboard(ref f)
                if f.text.is_empty() && f.prompt_for_value && f.prompt_text == "Enter:"
        ));
    }

    #[test]
    fn set_clip_untouched_ok_preserves_padded_and_whitespace_text() {
        // Stored padding / blank lines round-trip through the macro
        // file and playback puts them on the clipboard verbatim, so
        // an OK that only edits the prompt must not trim them away;
        // a whitespace-only stored text (e.g. a lone line break) is
        // real payload, not the blank this dialog rejects.
        for stored in ["  hello\r\n\r\n", "\r\n", "   "] {
            let cmd = shared(SetClipboardCommand::new(stored));
            let mut draft = SetClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            draft.prompt_text = "Enter:".into();
            draft.commit(&cmd).unwrap();
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::SetClipboard(ref f)
                        if f.text == stored && f.prompt_text == "Enter:"
                ),
                "stored {stored:?} must survive an untouched OK"
            );
        }
        // Editing a whitespace-only text into different whitespace
        // is newly entered blank text and still rejects.
        let cmd = shared(SetClipboardCommand::new("   "));
        assert!(matches!(
            SetClipDraft {
                clip_text: "  ".into(),
                prompt_for_value: false,
                prompt_text: String::new(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused { .. })
        ));
    }

    #[test]
    fn set_clip_rejects_blank_without_prompt() {
        let cmd = shared(SetClipboardCommand::new("x"));
        assert_eq!(
            SetClipDraft {
                clip_text: "  ".into(),
                prompt_for_value: false,
                prompt_text: String::new(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_CLIP_TEXT_MESSAGE,
                focus: "clip",
            })
        );
    }

    #[test]
    fn set_clip_rejects_unrepresentable_spellings() {
        // SET CLIPBOARD text is an escaped MIDDLE field: literal
        // " :: " / "{#crlf#}" unescape to other text and stay
        // refused. A trailing " :" and the overlapping " : : "
        // reload exact now (the loader returns the merged colon
        // to the text, and the writer picks an encoding of an
        // overlapping text verified against the flag/prompt tail),
        // so they are enterable below; a lone ":" re-splits to
        // itself and is representable.
        let cmd = shared(SetClipboardCommand::new("orig"));
        for bad in ["a :: b", "x{#crlf#}y"] {
            assert!(
                matches!(
                    SetClipDraft {
                        clip_text: bad.into(),
                        prompt_for_value: false,
                        prompt_text: String::new(),
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "text {bad:?} must be rejected"
            );
        }
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::SetClipboard(ref f) if f.text == "orig"
        ));
        // Representable neighbours stay accepted (trimmed store).
        // A trailing NUL included: this is a middle field, so the
        // NUL sits before the flag separator, not at the line
        // boundary the loader strips padding from.
        for ok in ["a : b", "a ::", ":: b", ":", "abc\0"] {
            SetClipDraft {
                clip_text: ok.into(),
                prompt_for_value: false,
                prompt_text: String::new(),
            }
            .commit(&cmd)
            .unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::SetClipboard(ref f) if f.text == ok
            ));
        }
        // Trailing-colon and overlapping-separator texts are
        // exact at the default prompt tail and at a changed one,
        // including a prompt that itself carries a separator.
        for (ok, prompt) in [
            ("foo :", "Please enter the text to store in clipboard:"),
            ("foo :", "Enter : value"),
            ("a : : b", "note"),
            ("a : : 1", "note"),
            ("a : : 1", "0 : x"),
            ("a : b :", "note"),
            ("a : : b :", "note"),
        ] {
            let cmd = shared(SetClipboardCommand::new("orig"));
            SetClipDraft {
                clip_text: ok.into(),
                prompt_for_value: false,
                prompt_text: prompt.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("SET CLIPBOARD {ok:?} rejected: {e:?}"));
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::SetClipboard(ref f)
                    if f.text == ok && f.prompt_text == prompt
            ));
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(lock_command(&back[0]).unwrap().to_line(), line, "{ok:?}");
        }
        // Prompt mode clears the stored text, so a stale
        // unrepresentable value must not block saving the prompt.
        SetClipDraft {
            clip_text: "a :: b".into(),
            prompt_for_value: true,
            prompt_text: "Enter:".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::SetClipboard(ref f)
                if f.text.is_empty() && f.prompt_for_value
        ));
    }

    // -- INCREMENT CLIPBOARD -----------------------------------------------------

    #[test]
    fn incr_clip_range_and_zero_check() {
        let cmd = shared(IncrementClipboardCommand { value: 1 });
        assert_eq!(
            IncrClipDraft {
                value_text: "0".into(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_VALUE_MESSAGE,
                focus: "value",
            })
        );
        (IncrClipDraft {
            value_text: "-250000".into(), // clamps to -100000
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IncrementClipboard(ref f) if f.value == -100_000
        ));
        assert_eq!(
            IncrClipDraft {
                value_text: "abc".into(),
            }
            .commit(&cmd),
            Err(DialogReject::InvalidNumber("Value"))
        );
    }

    // -- TYPE TEXT / DATE / ENVIRONMENT --------------------------------------------

    #[test]
    fn type_text_verbatim_and_blank_rejected() {
        let cmd = shared(TypeTextCommand {
            text: String::new(),
        });
        (TypeTextDraft {
            text_value: "  spaced  ".into(),
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "  spaced  "
        ));
        assert_eq!(
            TypeTextDraft {
                text_value: " ".into(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "text",
            })
        );
    }

    #[test]
    fn type_text_untouched_whitespace_only_stored_text_is_kept() {
        // Whitespace-only text is real payload: it round-trips
        // through the macro file and playback pastes it verbatim,
        // so opening such a command and pressing OK untouched must
        // keep it instead of rejecting it as blank. The form may
        // return LF for a stored CRLF; that still counts untouched.
        for (stored, from_form) in [
            (" ", " "),
            ("\t", "\t"),
            (" \t ", " \t "),
            ("\r\n", "\n"),
            ("\u{00A0}", "\u{00A0}"),
        ] {
            let cmd = shared(TypeTextCommand {
                text: stored.into(),
            });
            TypeTextDraft {
                text_value: from_form.into(),
            }
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("stored {stored:?} untouched OK rejected: {e:?}"));
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::PlainText(ref f) if f.text == stored
                ),
                "stored {stored:?} must be kept verbatim"
            );
        }
        // Newly entered blank text still rejects: editing a stored
        // whitespace text into different whitespace, clearing it,
        // and the empty insert default alike.
        let cmd = shared(TypeTextCommand { text: " ".into() });
        for edited in ["  ", "\t", ""] {
            assert_eq!(
                TypeTextDraft {
                    text_value: edited.into(),
                }
                .commit(&cmd),
                Err(DialogReject::MessageFocused {
                    text: INVALID_TEXT_MESSAGE,
                    focus: "text",
                }),
                "edited blank {edited:?} must reject"
            );
        }
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == " "
        ));
    }

    #[test]
    fn type_text_rejects_unrepresentable_spellings() {
        // TYPE TEXT is an escaped last field whose loader re-joins
        // the tail: " : ", the overlapping " : : ", line breaks, a
        // trailing " :" and a lone ":" all round-trip (the writer
        // appends a sacrificial " :" for the loader strip), but
        // literal " :: " / "{#crlf#}" are read back as " : " / a
        // line break. The dialog must refuse those instead of
        // letting save silently corrupt the typed text; the command
        // stays untouched on every reject.
        let cmd = shared(TypeTextCommand {
            text: "orig".into(),
        });
        for bad in ["a :: b", "line1{#crlf#}line2", "{#crlf#}"] {
            assert!(
                matches!(
                    TypeTextDraft {
                        text_value: bad.into(),
                    }
                    .commit(&cmd),
                    Err(DialogReject::Message(_))
                ),
                "text {bad:?} must be rejected"
            );
        }
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "orig"
        ));
        // Representable neighbours stay accepted verbatim: the
        // separator itself, a trailing colon with a trailing space,
        // "::" without both surrounding spaces, SendKeys-looking
        // syntax (TYPE TEXT pastes literally), tab, combining marks
        // and astral-plane emoji.
        for ok in [
            "a : b",
            "a : : b",
            "a : :: b",
            // Overlapping " : " + literal " :: ": the writer picks
            // an alternative encoding the loader reads back exact.
            "a : : :: b",
            "foo :",
            ":",
            "foo : ",
            "a ::",
            ":: b",
            "{ENTER} +^%~ (x)",
            "tab\there e\u{301} \u{1F600}",
            // A NUL round-trips anywhere, trailing included: the
            // writer shields a trailing one behind the sacrificial
            // suffix instead of leaving it as line-boundary padding.
            "a\0b",
            "\0abc",
            "abc\0",
            "\0",
            "a :\0",
            "a : \0",
        ] {
            TypeTextDraft {
                text_value: ok.into(),
            }
            .commit(&cmd)
            .unwrap();
            assert!(
                matches!(
                    fields(&cmd),
                    EditDialogFields::PlainText(ref f) if f.text == ok
                ),
                "text {ok:?} must be stored verbatim"
            );
            let line = lock_command(&cmd).unwrap().to_line();
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(
                lock_command(&back[0]).unwrap().to_line(),
                line,
                "text {ok:?} must survive save/reload"
            );
        }
        // Multi-line text ending in a NUL: stored with CRLF, and
        // the shielded trailing NUL survives save/reload.
        TypeTextDraft {
            text_value: "a\n\0".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "a\r\n\0"
        ));
        let line = lock_command(&cmd).unwrap().to_line();
        let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
        assert_eq!(lock_command(&back[0]).unwrap().to_line(), line);
    }

    #[test]
    fn multiline_drafts_store_crlf_like_loaded_macros() {
        // Typed/pasted multiline text arrives with LF (or a lone CR);
        // stored text must carry CRLF so it matches the same macro
        // after save/reload instead of changing under the user.
        let cmd = shared(TypeTextCommand {
            text: String::new(),
        });
        (TypeTextDraft {
            text_value: "a\nb\rc\r\nd".into(),
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "a\r\nb\r\nc\r\nd"
        ));
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "TYPE TEXT : a{#crlf#}b{#crlf#}c{#crlf#}d"
        );
    }

    #[test]
    fn type_date_trims_format() {
        let cmd = shared(TypeDateCommand::default());
        // Command default is MM/dd/yyyy hh:mm:ss; a loaded draft carries it.
        let d = TypeDateDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.format_text, "MM/dd/yyyy hh:mm:ss");
        (TypeDateDraft {
            format_text: "  yyyy-MM-dd  ".into(),
        })
        .commit(&cmd)
        .unwrap();
        assert_eq!(
            lock_command(&cmd).unwrap().to_line(),
            "TYPE DATE : yyyy-MM-dd"
        );
    }

    #[test]
    fn type_date_rejects_format_that_throws_at_playback() {
        // Playback's date formatter throws (execution-error dialog,
        // clipboard left cleared) on a single character that is not
        // a standard specifier ("H" is the natural typo for the
        // hour), an unterminated quoted literal, a trailing "%" or
        // "\", "%%", and an f/F run past seven. The dialog used to
        // accept all of these on OK and only fail when the macro
        // played; a newly entered one must be refused while the
        // dialog is still open, leaving the stored format intact.
        for bad in [
            "H",
            "-",
            "yyyy-'MM",
            "HH%",
            "HH%%mm",
            "yyyy\\",
            "ss.ffffffff",
            "ss.FFFFFFFF",
        ] {
            let cmd = shared(TypeDateCommand::default());
            let reject = (TypeDateDraft {
                format_text: bad.into(),
            })
            .commit(&cmd)
            .unwrap_err();
            assert!(
                matches!(reject, DialogReject::MessageFocused { focus: "format", .. }),
                "{bad:?} rejected with {reject:?}"
            );
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                "TYPE DATE : MM/dd/yyyy hh:mm:ss",
                "{bad:?} must not overwrite the stored format"
            );
        }
        // Valid spellings still save: a standard single character,
        // %x forcing a custom specifier, quoted literals, escaped
        // characters, and a seven-digit fraction.
        for good in ["d", "G", "%H", "HH 'o''clock'", "yyyy\\-MM", "ss.fffffff"] {
            let cmd = shared(TypeDateCommand::default());
            (TypeDateDraft {
                format_text: good.into(),
            })
            .commit(&cmd)
            .unwrap_or_else(|e| panic!("{good:?} rejected with {e:?}"));
            assert_eq!(
                lock_command(&cmd).unwrap().to_line(),
                format!("TYPE DATE : {good}")
            );
        }
        // An untouched stored invalid format (hand-edited file)
        // stays saveable on a plain OK, like an unmatchable stored
        // regex: refusing it would trap the dialog with no edit
        // the user asked for, and playback behaviour is unchanged.
        let cmd = shared(TypeDateCommand {
            format_string: "H".into(),
        });
        let d = TypeDateDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        d.commit(&cmd).unwrap();
        assert_eq!(lock_command(&cmd).unwrap().to_line(), "TYPE DATE : H");
    }

    #[test]
    fn type_envir_load_always_empty_like_csharp() {
        // C# EditTypeEnvirForm_Load fills the combo but never restores
        // VarName — the dialog opens blank even for a stored name.
        let cmd = shared(TypeEnvironmentCommand {
            var_name: "PATH".into(),
        });
        let d = TypeEnvirDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.var_name_text, "");
    }

    #[test]
    fn type_envir_verbatim_name() {
        let cmd = shared(TypeEnvironmentCommand {
            var_name: String::new(),
        });
        (TypeEnvirDraft {
            var_name_text: "PATH".into(),
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "PATH"
        ));
        assert_eq!(
            TypeEnvirDraft {
                var_name_text: " ".into(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_TEXT_MESSAGE,
                focus: "var",
            })
        );
    }

    #[test]
    fn type_envir_spelling_healing_and_unresolvable_names() {
        // Regression: the dialog stored the typed name verbatim, so
        // a padded paste (`" PATH "`), the `%PATH%` spelling, or a
        // case variant of a defined variable was accepted, saved,
        // and then never found at playback (the name lookup is
        // exact), typing nothing. A spelling that names nothing
        // here while a trimmed / unwrapped / case-folded form
        // names a defined variable now stores that spelling; a
        // literal defined spelling wins verbatim, and a name with
        // no defined form here stays verbatim for the machine
        // where it is defined. Names no environment can hold (`=`,
        // a line break from the combo) are refused up front.
        std::env::set_var("OPENREC_DLG_HEAL", "1");
        std::env::set_var(" OPENREC_DLG_PADDED ", "padded");
        std::env::set_var("OPENREC_DLG_PADDED", "plain");
        let stored = |text: &str| -> Result<String, DialogReject> {
            let cmd = shared(TypeEnvironmentCommand {
                var_name: String::new(),
            });
            TypeEnvirDraft {
                var_name_text: text.into(),
            }
            .commit(&cmd)?;
            Ok(match fields(&cmd) {
                EditDialogFields::PlainText(f) => f.text,
                other => panic!("unexpected fields {other:?}"),
            })
        };
        assert_eq!(stored("  openrec_dlg_heal  ").unwrap(), "OPENREC_DLG_HEAL");
        assert_eq!(stored("%openrec_dlg_heal%").unwrap(), "OPENREC_DLG_HEAL");
        assert_eq!(stored("OPENREC_DLG_HEAL").unwrap(), "OPENREC_DLG_HEAL");
        // The literal padded name is defined, so it wins verbatim
        // over its trimmed form.
        assert_eq!(
            stored(" OPENREC_DLG_PADDED ").unwrap(),
            " OPENREC_DLG_PADDED "
        );
        // No defined form here: verbatim, padding included.
        assert_eq!(
            stored("  OPENREC_DLG_MISSING_XYZ  ").unwrap(),
            "  OPENREC_DLG_MISSING_XYZ  "
        );
        // A lone `\r` is a line break too (a defined name picked
        // from the combo can carry one): only `\n` was refused, so
        // `single_line_text` silently stripped the `\r` and stored
        // a different name than the one picked/typed. The
        // pasted-CRLF artefact (`\r` + space) stays accepted
        // (pinned in `single_line_pasted_crlf_survives_save_reload`).
        for bad in [
            "A=B",
            "OPENREC_DLG_HEAL=1",
            "A\nB",
            "A\rB",
            "A\r",
            "\rA",
            "A\r\nB",
        ] {
            assert!(
                matches!(
                    stored(bad),
                    Err(DialogReject::MessageFocused { focus: "var", .. })
                ),
                "TYPE ENVIRONMENT {bad:?} must be rejected"
            );
        }
        std::env::remove_var("OPENREC_DLG_HEAL");
        std::env::remove_var(" OPENREC_DLG_PADDED ");
        std::env::remove_var("OPENREC_DLG_PADDED");
    }

    #[test]
    fn single_line_pasted_crlf_survives_save_reload() {
        // Pasting CRLF text into a single-line editor: Slint turns `\n`
        // into a space but keeps the `\r`. Every verbatim/trimmed
        // single-line field below used to store that raw `\r`, which
        // splits the saved `.mcr` line on reload (the loader splits on
        // a lone `\r` too) — paths/captions truncated, trailing fields
        // shifted onto a garbage line. Multiline editors (SET CLIPBOARD
        // text, TYPE TEXT) are NOT covered: their `to_line` escapes.
        fn line(cmd: &SharedCommand) -> String {
            let line = lock_command(cmd).unwrap().to_line();
            assert!(!line.contains('\r'), "raw CR in saved line: {line:?}");
            let back = mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(back.len(), 1, "reload split the line: {line:?}");
            let reloaded = lock_command(&back[0]).unwrap().to_line();
            reloaded
        }

        let cmd = shared(FileOpenCommand {
            filename: "old".into(),
            arguments: String::new(),
            run_as_administrator: false,
        });
        FileOpenDraft {
            path_text: "C:\\my\r app.exe".into(),
            parameters_text: "--a\r b".into(),
            run_as_admin: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "OPEN FILE : C:\\my app.exe : --a b : 0");

        let cmd = shared(CopyFileCommand {
            from_filename: "a".into(),
            to_filename: "b".into(),
        });
        CopyFileDraft {
            from_text: "a\r 1.txt".into(),
            to_text: "b\r 2.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "COPY FILE : a 1.txt : b 2.txt");

        let cmd = shared(DeleteFileCommand {
            filename: "x".into(),
        });
        DelFileDraft {
            path_text: "x\r y.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "DELETE FILE : x y.txt");

        let cmd = shared(IfFileExistsCommand {
            filename: "x".into(),
        });
        IfFileExistsDraft {
            path_text: "x\r y.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "IF FILE EXISTS : x y.txt");

        let cmd = shared(SwitchToWindowCommand {
            window_caption: "old".into(),
            treat_as_regex: false,
        });
        WindowTitleDraft {
            window_title_text: "My\r App".into(),
            treat_as_regex: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "SWITCH TO WINDOW : My App : 0");

        let cmd = shared(MoveWindowCommand {
            window_caption: "old".into(),
            treat_as_regex: false,
            state: 2,
            rect: Rect::new(0, 0, 10, 10),
        });
        MoveWndDraft {
            window_title_text: "My\r App".into(),
            x_text: "0".into(),
            y_text: "0".into(),
            width_text: "10".into(),
            height_text: "10".into(),
            ..Default::default()
        }
        .commit(&cmd)
        .unwrap();
        assert!(
            line(&cmd).starts_with("MOVE WINDOW : My App :"),
            "{}",
            line(&cmd)
        );

        let cmd = shared(IfProcessExistsCommand {
            process_name: "old".into(),
            treat_as_regex: false,
        });
        IfProcessDraft {
            process_name_text: "note\r pad".into(),
            treat_as_regex: false,
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "IF PROCESS EXISTS : note pad : 0");

        // SET CLIPBOARD prompt is single-line (the clip text is not).
        let cmd = shared(SetClipboardCommand::new("old"));
        SetClipDraft {
            clip_text: String::new(),
            prompt_for_value: true,
            prompt_text: "Enter\r value:".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "SET CLIPBOARD :  : 1 : Enter value:");

        let cmd = shared(TypeDateCommand::default());
        TypeDateDraft {
            format_text: "yyyy\r MM".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "TYPE DATE : yyyy MM");

        let cmd = shared(TypeEnvironmentCommand {
            var_name: String::new(),
        });
        TypeEnvirDraft {
            var_name_text: "MY\r VAR".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert_eq!(line(&cmd), "TYPE ENVIRONMENT : MY VAR");
    }

    #[test]
    fn untouched_unholdable_fields_stay_verbatim_on_ok() {
        // A stored value the single-line field cannot hold (CR/LF
        // in a path/caption/prompt/format, or a padded/quoted path
        // spelling) used to be overwritten by the field's mangled
        // or healed spelling on OK, even when the user only edited
        // another field. The form hands an LF back as a space and
        // keeps the CR, so the drafts below carry that shape.
        // Untouched fields keep the stored value verbatim; a field
        // edited to a different value still wins (paste healing
        // included).
        let cmd = shared(FileOpenCommand {
            filename: "dir/my\r\napp.exe".into(),
            arguments: "--opt\r\nvalue".into(),
            run_as_administrator: false,
        });
        FileOpenDraft {
            path_text: "dir/my\r app.exe".into(),
            parameters_text: "--opt\r value".into(),
            run_as_admin: true, // the only edit
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FileOpen(ref f)
                if f.filename == "dir/my\r\napp.exe"
                    && f.arguments == "--opt\r\nvalue"
                    && f.run_as_administrator
        ));

        // Padded/quoted stored paths are verbatim too, while the
        // other COPY FILE field is edited.
        let cmd = shared(CopyFileCommand {
            from_filename: "  \"from dir/a.txt\"  ".into(),
            to_filename: "b.txt".into(),
        });
        CopyFileDraft {
            from_text: "  \"from dir/a.txt\"  ".into(),
            to_text: "c.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::CopyFile(ref f)
                if f.from_filename == "  \"from dir/a.txt\"  " && f.to_filename == "c.txt"
        ));

        let cmd = shared(DeleteFileCommand {
            filename: "gone\nfile.txt".into(),
        });
        DelFileDraft {
            path_text: "gone file.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FilePath(ref f) if f.filename == "gone\nfile.txt"
        ));

        let cmd = shared(IfFileExistsCommand {
            filename: "dir\n*.txt".into(),
        });
        IfFileExistsDraft {
            path_text: "dir *.txt".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FilePath(ref f) if f.filename == "dir\n*.txt"
        ));

        // Caption/process fields: toggling regex must not mangle.
        let cmd = shared(SwitchToWindowCommand {
            window_caption: "My\r\nApp".into(),
            treat_as_regex: false,
        });
        WindowTitleDraft {
            window_title_text: "My\r App".into(),
            treat_as_regex: true,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::WindowCaption(ref f)
                if f.window_caption == "My\r\nApp" && f.treat_as_regex
        ));

        let cmd = shared(MoveWindowCommand {
            window_caption: "My\nApp".into(),
            treat_as_regex: false,
            state: 2,
            rect: Rect::new(0, 0, 10, 10),
        });
        MoveWndDraft {
            window_title_text: "My App".into(),
            x_text: "5".into(),
            y_text: "0".into(),
            width_text: "10".into(),
            height_text: "10".into(),
            ..Default::default()
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f) if f.window_caption == "My\nApp"
        ));

        let cmd = shared(IfProcessExistsCommand {
            process_name: "note\npad".into(),
            treat_as_regex: false,
        });
        IfProcessDraft {
            process_name_text: "note pad".into(),
            treat_as_regex: true,
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::ProcessName(ref f)
                if f.process_name == "note\npad" && f.treat_as_regex
        ));

        // Trimmed single-line fields (SET CLIPBOARD prompt, TYPE
        // DATE format) keep a stored CR/LF/padding when untouched.
        let mut clip = SetClipboardCommand::new("old");
        clip.set_prompt_for_value(true);
        clip.prompt_text = "  Enter\r\nvalue:  ".into();
        let cmd = shared(clip);
        SetClipDraft {
            clip_text: String::new(),
            prompt_for_value: true,
            prompt_text: "  Enter\r value:  ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::SetClipboard(ref f) if f.prompt_text == "  Enter\r\nvalue:  "
        ));

        let cmd = shared(TypeDateCommand {
            format_string: "yyyy\nMM".into(),
        });
        TypeDateDraft {
            format_text: "yyyy MM".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::PlainText(ref f) if f.text == "yyyy\nMM"
        ));

        // Editing the field itself still wins, healing included.
        let cmd = shared(DeleteFileCommand {
            filename: "gone\nfile.txt".into(),
        });
        DelFileDraft {
            path_text: "  \"other.txt\"  ".into(),
        }
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FilePath(ref f) if f.filename == "other.txt"
        ));
    }

    // -- wrong-command guards ----------------------------------------------------

    #[test]
    fn drafts_reject_wrong_command_variant() {
        let real = shared(DeleteFileCommand {
            filename: "f".into(),
        });
        // A FileOpen draft must not write into a DELETE FILE command.
        assert_eq!(
            FileOpenDraft {
                path_text: "p".into(),
                ..Default::default()
            }
            .commit(&real),
            Err(DialogReject::WrongCommand)
        );
        // And a window-title draft must not write into TYPE TEXT.
        let text_cmd = shared(TypeTextCommand { text: "t".into() });
        assert_eq!(
            WindowTitleDraft {
                window_title_text: "t".into(),
                treat_as_regex: false,
            }
            .commit(&text_cmd),
            Err(DialogReject::WrongCommand)
        );
        // PlainText drafts DO accept each other's commands (shared
        // payload): TYPE DATE fields write into TYPE TEXT — the shell
        // pairs dialogs by command_name so this can't happen in practice.
        let date_cmd = shared(TypeDateCommand::default());
        (TypeTextDraft {
            text_value: "yyyy".into(),
        })
        .commit(&date_cmd)
        .unwrap();
        assert!(matches!(
            fields(&date_cmd),
            EditDialogFields::PlainText(ref f) if f.text == "yyyy"
        ));
    }

    #[test]
    fn mcr_roundtrip_keeps_dialog_fields() {
        // Parsed commands expose the same dialog fields as literals.
        let cmd = mcr::shared_command(FileOpenCommand {
            filename: "a".into(),
            arguments: "b".into(),
            run_as_administrator: true,
        });
        let d = FileOpenDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.path_text, "a");
        assert_eq!(d.parameters_text, "b");
        assert!(d.run_as_admin);
    }

    #[test]
    fn env_var_names_sorted() {
        let names = env_var_names();
        let mut sorted = names.clone();
        sort_case_insensitive(&mut sorted);
        assert_eq!(names, sorted);
    }

    #[test]
    fn if_test_result_text_verbatim() {
        assert_eq!(if_test_result_text(true), "True");
        assert_eq!(if_test_result_text(false), "False");
    }

    // -- T4 (audit w4 §4.4 / w3-edit-flow-e2e F1): out-of-range stored
    // numerics ---------------------------------------------------------
    //
    // `NumericUpDown.Value` throws on out-of-range writes. IncrClip
    // loads the stored value verbatim and preserves it on an
    // untouched OK (see its test below), like the other preserved
    // fields. MoveWnd is the
    // deliberate exception below: its designer range cannot represent
    // negative virtual-screen coordinates at all, so mirroring the
    // blank-to-"0" load destroyed stored rects on a no-op OK.

    #[test]
    fn move_wnd_negative_and_wide_rect_round_trips() {
        // A window on a monitor left of / above the primary has
        // negative X/Y; a spanned window can exceed the old 10000
        // size cap. Load must show the stored rect verbatim and a
        // no-op OK must keep it — in Normal AND in Maximize (rect
        // fields disabled there, so their text is load output, not
        // user input).
        for state in [0, 2] {
            // stored 0 = Normal, stored 2 = Maximized
            let cmd = shared(MoveWindowCommand {
                window_caption: "w".into(),
                treat_as_regex: false,
                state,
                rect: Rect::new(-1920, -200, 1920, 880), // 3840x1080 at (-1920,-200)
            });
            let d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(d.x_text, "-1920");
            assert_eq!(d.y_text, "-200");
            assert_eq!(d.width_text, "3840");
            assert_eq!(d.height_text, "1080");
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::MoveWindow(ref f)
                    if f.rect == Rect::new(-1920, -200, 1920, 880) && f.state == state
            ));
        }

        // Width past the old 10000 cap survives too.
        let cmd = shared(MoveWindowCommand {
            window_caption: "w".into(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(10, 20, 20_010, 120), // width = 20000
        });
        let d = MoveWndDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
        assert_eq!(d.width_text, "20000");
        d.commit(&cmd).unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::MoveWindow(ref f) if f.rect == Rect::new(10, 20, 20_010, 120)
        ));

        // The GetWndPos probe applies a negative rect verbatim.
        let mut d = MoveWndDraft::default();
        d.apply_window_probe(move_wnd_probe(0, Rect::new(-800, -100, 800, 700)));
        assert_eq!(d.x_text, "-800");
        assert_eq!(d.y_text, "-100");
        assert_eq!(d.width_text, "1600");
        assert_eq!(d.height_text, "800");
    }

    #[test]
    fn incr_clip_out_of_range_and_zero_stored_values_survive_untouched_ok() {
        // The loader accepts the full i32 range (and 0) and playback
        // adds the stored value verbatim, but the dialog field only
        // spans -100000..=100000 and fresh input rejects 0. Such a
        // stored command used to be uneditable: out-of-range values
        // refused to open at all (silently, like a cancel), and a
        // stored 0 wedged OK. Load now shows the stored value
        // verbatim and an untouched OK keeps it; editing the text
        // opts back into the usual clamp / zero rejection.
        for stored in [200_000, -250_000, i32::MAX, i32::MIN, 0] {
            let cmd = shared(IncrementClipboardCommand { value: stored });
            let d = IncrClipDraft::load(&*lock_command(&cmd).unwrap())
                .unwrap_or_else(|| panic!("stored {stored} must open"));
            assert_eq!(d.value_text, stored.to_string());
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IncrementClipboard(ref f) if f.value == stored
            ));
        }
        // Editing an out-of-range stored value clamps like fresh
        // input; editing it to zero still rejects.
        let cmd = shared(IncrementClipboardCommand { value: 200_000 });
        (IncrClipDraft {
            value_text: "250000".into(),
        })
        .commit(&cmd)
        .unwrap();
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::IncrementClipboard(ref f) if f.value == 100_000
        ));
        let cmd = shared(IncrementClipboardCommand { value: 0 });
        assert_eq!(
            IncrClipDraft {
                value_text: "0.5".into(),
            }
            .commit(&cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_VALUE_MESSAGE,
                focus: "value",
            })
        );
        // In-range values still load and round-trip verbatim.
        for stored in [-100_000, -1, 1, 100_000] {
            let cmd = shared(IncrementClipboardCommand { value: stored });
            let d = IncrClipDraft::load(&*lock_command(&cmd).unwrap()).unwrap();
            assert_eq!(d.value_text, stored.to_string());
            d.commit(&cmd).unwrap();
            assert!(matches!(
                fields(&cmd),
                EditDialogFields::IncrementClipboard(ref f) if f.value == stored
            ));
        }
    }

    #[test]
    fn closed_dialog_blocks_queued_test_and_browse() {
        crate::ui_test_harness::run_on_ui_thread(closed_dialog_blocks_queued_test_and_browse_body);
    }

    fn closed_dialog_blocks_queued_test_and_browse_body() {
        // A form that was never shown is in the same state as one
        // the close paths hid: `dialog_is_open` is false. A queued
        // IF Test must not save its draft onto the live command
        // (that would commit an edit the user just cancelled), and
        // a queued browse must not open the picker.
        let form = EditIfFileExistsForm::new().unwrap();
        assert!(!dialog_is_open(&form));
        let cmd = shared(IfFileExistsCommand {
            filename: "stored.xyz".into(),
        });
        let draft = IfFileExistsDraft {
            path_text: "cancelled-edit.xyz".into(),
        };
        let host = MockHost::new();
        let hooks = Edit2DialogHooks::default();
        assert_eq!(draft.test(&cmd, &host, &hooks, &form), None);
        assert!(matches!(
            fields(&cmd),
            EditDialogFields::FilePath(ref f) if f.filename == "stored.xyz"
        ));

        let picked = Rc::new(Cell::new(false));
        let picked2 = picked.clone();
        let browse_hooks = Edit2DialogHooks {
            pick_file: Some(Rc::new(move |_, _, _, _| {
                picked2.set(true);
                Some("picked.xyz".to_string())
            })),
            ..Default::default()
        };
        apply_browse(
            &form.as_weak(),
            &browse_hooks,
            BrowseTarget::IfFileExistsPath,
            "stored.xyz",
            "stored.xyz",
            |f| f.get_path_text().to_string(),
            |f, path| f.set_path_text(path.into()),
        );
        assert!(!picked.get(), "browse on a closed dialog opened the picker");
        assert_ne!(form.get_path_text().as_str(), "picked.xyz");
    }

    /// Source pin (the callbacks need a live window): every batch-2
    /// auxiliary callback wired in this file checks `dialog_is_open`
    /// before acting, and the four IF Test helpers guard before
    /// saving the draft. OK/Cancel/native-X are guarded by the
    /// shell's once-claim in `attach_ok_cancel`; a validation-
    /// rejected OK keeps the dialog shown, so retries stay live.
    #[test]
    fn batch2_close_paths_are_single_shot() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialogs_edit2.rs"),
        )
        .unwrap();
        // Production code only (the tests above call the guard too).
        // Split on the test module, not the first `#[cfg(test)]`:
        // a test-only helper above the production code would
        // otherwise truncate the pin to the file header.
        let src = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        // 4 IF Test + browse open/write-back (2) + Test launch +
        // 6 refresh + title-picked + get-size = 15 guarded sites.
        assert_eq!(
            src.matches("dialog_is_open(").count(),
            15,
            "every batch-2 aux callback must guard on dialog_is_open"
        );
        // Each aux callback chunk carries its guard before its effect.
        for (cb, effect) in [
            ("form.on_test_launch", "test_launch(&cmd"),
            ("form.on_title_picked", "set_get_size_text"),
            ("form.on_get_size", "probe(&title)"),
        ] {
            let chunk = src.split(cb).nth(1).expect("callback present");
            let guard = chunk.find("dialog_is_open").expect("aux guard");
            let effect_at = chunk.find(effect).expect("aux effect");
            assert!(guard < effect_at, "{cb} guard must run before {effect}");
        }
        assert_eq!(
            src.split("form.on_refresh_list").count() - 1,
            6,
            "six refresh callbacks"
        );
        for chunk in src.split("form.on_refresh_list").skip(1) {
            let guard = chunk.find("dialog_is_open").expect("refresh guard");
            let effect = chunk
                .find("_for_dialog(&*host)")
                .expect("refresh enumeration");
            assert!(guard < effect, "refresh guard must run before enumerating");
        }
    }
}
