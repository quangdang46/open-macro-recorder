//! Glue for the batch-1 edit dialogs — `EditMouseForm`,
//! `EditKeyboardForm`, `EditDelayForm`, `EditWaitForWindowForm`,
//! `EditWaitForUserForm`, `EditWaitProcessForm` — ports of
//! `EditForms/{EditMouseForm,EditKeyboardForm,EditDelayForm,
//! EditWaitForWindowForm,EditWaitForUserForm,EditWaitProcessForm}.cs`.
//!
//! Structure mirrors `dialogs_edit3.rs`: plain-Rust `*Draft` structs that
//! map 1:1 onto the `.slint` in-out properties, `load`/`apply` against
//! `&dyn MacroCommand` via the `edit_dialog_fields`/
//! `apply_edit_dialog_fields` accessors added to the engine (no
//! downcasting), and `from_form`/`apply_to_form` Slint wrappers. The
//! `open_edit_*` functions are the optional one-call lifecycle the shell
//! can use instead of wiring callbacks itself; `WaitForCursorCommand`
//! intentionally has no entry point (non-editable, like the specified).
//!
//! spec-faithful quirks preserved:
//! - `SaveCommand` persists `WheelDelta` for `Wheel` and
//!   `HorizontalWheel` (both enable the delta box and playback).
//! - `EditKeyboardForm` index 0 (`"key by keycode..."`) wins over typed
//!   text exactly like `SelectedIndex == 0` in C#.
//! - `EditDelayForm` only assigns `tbRandomizeMS` when `Randomize` is
//!   checked, so an unchecked dialog round-trips `RandomizeMilliseconds`
//!   to 0.
//! - `EditWaitForUserForm.SaveCommand` writes `Key`/`Modifiers` only in
//!   hotkey mode (enforced again in the engine accessor).
//! - Wait dialogs save the caption/process text verbatim (no trim,
//!   pasted CR stripped — [`single_line_text`]);
//!   only the emptiness check trims, and a blank value shows a
//!   `MessageBox` and keeps the dialog open (`PreventFormClose`).
//! - NumericUpDown fields can't hold invalid text in C#; the free-text
//!   port rejects unparseable input on OK and clamps to the control's
//!   designer Minimum/Maximum (documented per field below).
//!
//! internal notes:
//! - `MessageBox.Show` / `WinApi.HideMacroRecorder` have no
//!   `PlatformHost` API — [`EditDialogHooks`] lets the shell supply them.
//! - Combo `Sorted = true` is approximated by a case-insensitive sort
//!   (the desktop UI uses the current culture's linguistic compare).
//! - The mouse F2/F3 keys and the delay HH/MM/SS/MSS sync run on Slint
//!   timers (100ms/50ms) rather than the desktop UI `KeyUp`/`ValueChanged`
//!   events — same visible behaviour, coarser granularity.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use openrecorder_engine::command::{
    middle_field_needs_sacrificial_tail, DelayDialogFields, EditDialogFields, IfClipDialogFields,
    KeyboardDialogFields, MacroCommand, MouseDialogFields, RepeatDialogFields,
    SetClipboardDialogFields, SharedCommand, WaitForProcessDialogFields, WaitForUserDialogFields,
    WaitForWindowDialogFields,
};
use openrecorder_engine::commands::input::SetClipboardCommand;
use openrecorder_engine::commands_if::IfClipboardCommand;
use openrecorder_engine::commands_wait::{
    wait_process_name_is_blank, wait_window_caption_is_blank, RepeatCommand,
};
use openrecorder_engine::primitives::{
    canonical_hotkey_vk, culture_contains, hotkey_chords_collide, is_armable_hotkey_vk,
    is_unbound_key_name, key_name_by_vk, keycode_escape_tail, vk_by_key_name,
    ClipboardCompareType, CoordinatesMode, HotkeyModifiers, KeyboardEventType, MouseEventCodes,
};
use openrecorder_engine::PlatformHost;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    EditDelayForm, EditKeyboardForm, EditMouseForm, EditWaitForUserForm, EditWaitForWindowForm,
    EditWaitProcessForm,
};

// ===========================================================================
// Shared types
// ===========================================================================

/// What the shell should do once an edit dialog closes — the specified
/// `DialogResult` of `ShowDialog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogOutcome {
    /// OK pressed and `SaveCommand` validation passed — fields applied.
    Confirmed,
    /// Cancel pressed, or the command wasn't editable at all.
    Cancelled,
}

/// Why a `*Draft::apply` refused to close the dialog — the specified
/// `PreventFormClose = true` + `MessageBox.Show` paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogReject {
    /// Blank required text; payload is the verbatim C# MessageBox body.
    Message(&'static str),
    /// Blank required text whose C# handler also calls
    /// `Control.Focus()` on the offending field before/with the
    /// `MessageBox.Show`; `focus` is the dialog-local key the Slint
    /// `focus-field(key)` function maps to that control.
    MessageFocused {
        text: &'static str,
        focus: &'static str,
    },
    /// A NumericUpDown-equivalent field held unparseable text; payload
    /// names the field for the notify message. The C# NumericUpDown
    /// can't hold invalid text, so this implementation-only reject has no
    /// `Control.Focus()` counterpart.
    InvalidNumber(&'static str),
    /// `edit_dialog_fields` returned `None`/a different variant — the
    /// command is not one of the six editable batch-1 types.
    WrongCommand,
}

impl DialogReject {
    /// The `focus-field` key of the specified `Control.Focus()` target, or
    /// `None` for rejects whose C# handler doesn't refocus a field.
    pub fn focus_key(&self) -> Option<&'static str> {
        match self {
            DialogReject::MessageFocused { focus, .. } => Some(focus),
            _ => None,
        }
    }
}

/// Implemented by every edit-dialog component that declares Slint
/// `public function focus-field(key: string)` — the specified `Control.Focus()`
/// target of a rejected `SaveCommand`. Implement via
/// [`impl_focus_field!`].
pub trait FocusField {
    /// `focus-field(key)` — `key` is [`DialogReject::focus_key`].
    fn focus_field(&self, key: &str);
}

/// `impl FocusField` for a Slint edit-dialog component — forwards to
/// the generated `invoke_focus_field`.
macro_rules! impl_focus_field {
    ($($t:ty),+ $(,)?) => {$(
        impl $crate::dialogs_edit1::FocusField for $t {
            fn focus_field(&self, key: &str) {
                self.invoke_focus_field(slint::SharedString::from(key));
            }
        }
    )+};
}
pub(crate) use impl_focus_field;

/// The `SaveCommand` rejection tail: `MessageBox.Show` plus
/// `Control.Focus()` on the field named by the reject (a no-op when the
/// reject doesn't name one — e.g. `MoveWnd`'s width/height check).
pub fn notify_reject_focus<C: FocusField + ?Sized>(
    form: &C,
    hooks: &EditDialogHooks,
    reject: &DialogReject,
) {
    notify_reject(hooks, reject);
    if let Some(key) = reject.focus_key() {
        form.focus_field(key);
    }
}

/// A `MessageBox.Show` request — the specified caption and icon kind that the
/// single-string notify used to flatten away.
#[derive(Debug, Clone)]
pub struct NotifyRequest {
    pub text: String,
    /// `MessageBox.Show(text, title)` caption; `None` for the
    /// single-argument form.
    pub title: Option<&'static str>,
    /// `MessageBoxIcon.Warning` (48) — the "Error" validation boxes —
    /// vs the default no-icon.
    pub warning: bool,
}

impl NotifyRequest {
    /// `MessageBox.Show(text, "Error", OK, Warning)` — the
    /// `SaveCommand` validation rejections.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            title: Some("Error"),
            warning: true,
        }
    }
    /// `MessageBox.Show(text, title)` — titled boxes ("Testing the
    /// IF-command", "IF statements tip", "Help").
    pub fn titled(text: impl Into<String>, title: &'static str) -> Self {
        Self {
            text: text.into(),
            title: Some(title),
            warning: false,
        }
    }
    /// `MessageBox.Show(text)` — default caption, no icon.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            title: None,
            warning: false,
        }
    }
}

/// Side-effects the shell supplies for the specified `MessageBox.Show` and
/// `WinApi.HideMacroRecorder` calls, which have no `PlatformHost`
/// equivalent. `None` fields are no-ops.
#[derive(Clone, Default)]
pub struct EditDialogHooks {
    /// `MessageBox.Show` — validation errors and the mouse `?` help
    /// link texts, with their C# captions/icons.
    pub notify: Option<Rc<dyn Fn(NotifyRequest)>>,
    /// `WinApi.HideMacroRecorder(owner.Handle)` — the mouse dialog's F3.
    /// `true` hides until the dialog closes (`ShowMacroRecorder` on
    /// `FormClosing`).
    pub hide_recorder: Option<Rc<dyn Fn()>>,
    /// `HideMacroRecorder`/`ShowMacroRecorder` pair for the
    /// `SelectorUtils` capture pickers — `true` while the picker is
    /// open, `false` on every close path.
    pub set_main_hidden: Option<Rc<dyn Fn(bool)>>,
    /// `BaseEditForm.btnOk_Click` sets `WasChanged` before validation —
    /// invoked at the top of every OK handler so rejected OKs still
    /// dirty the document (test/help buttons must NOT call it).
    pub mark_dirty: Option<Rc<dyn Fn()>>,
    /// `BaseEditForm.PreventFormClose` — armed by a FAILED
    /// `SaveCommand` on the `btnTest` path; the dialog's close
    /// chokepoint consumes it once (the NEXT close of any kind is
    /// cancelled). `None` for dialogs without a Test button.
    pub prevent_form_close: Option<Rc<Cell<bool>>>,
}

/// `SaveCommand`'s `PreventFormClose = true` on the `btnTest` path —
/// every `test*` helper calls this when `apply` rejects so the NEXT
/// close attempt is cancelled once (the specified `OnClosing` quirk).
pub(crate) fn arm_prevent_form_close(hooks: &EditDialogHooks) {
    if let Some(cell) = &hooks.prevent_form_close {
        cell.set(true);
    }
}

/// Text from a single-line editor, made safe to store in a command.
///
/// Pasting CRLF text into a single-line Slint `TextInput` turns `\n`
/// into a space but keeps the `\r`. A stored raw `\r` corrupts the
/// macro on save/reload: the `.mcr` loader splits lines on a lone `\r`
/// too, so everything after it silently becomes a separate garbage
/// line (a COMMENT truncates, a LABEL/GOTO pair stops matching, a
/// path/caption loses its tail). Dropping `\r` and mapping `\n` to a
/// space makes a pasted CRLF pair collapse to the one space Slint
/// already substituted. Multiline editors (MESSAGE BOX, IF
/// MESSAGE/CLIPBOARD, RUN CSHARP, SET CLIPBOARD text, TYPE TEXT) must
/// NOT use this — their `to_line` escapes real newlines. Numeric/hex
/// fields don't need it either: their parsers trim, and an interior
/// `\r` simply rejects like other garbage.
pub(crate) fn single_line_text(text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_string();
    }
    text.chars()
        .filter_map(|c| match c {
            '\r' => None,
            '\n' => Some(' '),
            _ => Some(c),
        })
        .collect()
}

/// Text from a path field, made safe to store: [`single_line_text`]
/// plus the paste artefacts around a hand-typed path — stray
/// leading/trailing whitespace and one pair of double quotes
/// wrapping the whole path (the "copy as path" spelling, quotes
/// included). Stored verbatim, that spelling missed at playback
/// (file-not-found, silently) even though the dialog accepted it.
/// Only a quote pair wrapping the whole path, with no quote
/// inside, strips — a quote inside the name is data. A literal
/// spelling that names a real entry (a Unix file really named
/// with surrounding quotes/spaces, dangling symlink included)
/// wins verbatim, matching the engine's playback resolution.
pub(crate) fn path_field_text(text: &str) -> String {
    let single = single_line_text(text);
    if std::fs::symlink_metadata(&single).is_ok() {
        return single;
    }
    openrecorder_engine::unquote_pasted_path(&single).into_owned()
}

/// A single-line dialog field resolved against the stored value it
/// was loaded from: `stored` is what OK writes back, `normalized`
/// is the field text after the dialog's normalisation
/// ([`single_line_text`], [`path_field_text`], trimming, ...).
pub(crate) struct SingleLineField {
    pub stored: String,
    pub normalized: String,
    /// The field still shows the stored value, judged by
    /// normalised spellings (see [`preserved_single_line_field`]).
    pub preserved: bool,
}

impl SingleLineField {
    /// Whether the representability rejects (field separator,
    /// trailing NUL, caption spelling, ...) still apply. A
    /// preserved value that normalisation would have changed is
    /// already stored as-is: refusing it would trap an unrelated
    /// edit (toggling a checkbox, changing the other path) until
    /// the user rewrites a value they never touched, so those
    /// checks run only for a value this OK actually introduces.
    pub fn needs_representability_check(&self) -> bool {
        !self.preserved || self.stored == self.normalized
    }
}

/// Resolve a single-line field against its stored value, keeping
/// the stored value verbatim while the field is untouched.
///
/// The field cannot hold every stored spelling: a CR/LF in the
/// value (a Unix file or window name, a prompt) comes back from
/// the form with the LF turned into a space, a padded/quoted path
/// spelling is healed by [`path_field_text`], and a trimmed field
/// loses its padding — so a plain OK, or editing only another
/// field, used to overwrite the stored value with the mangled or
/// healed spelling. Judging "untouched" by normalised spellings
/// (the launcher edit dialog's rule) makes that OK a no-op for
/// the field; editing the field to a value that normalises
/// differently still wins, paste healing included. A typed
/// spelling that normalises to the same text as the stored one
/// is indistinguishable from untouched, so the stored value wins
/// there too.
///
/// Callers validate blank/length/scheme on `normalized` (the
/// spelling the user sees) and gate the representability rejects
/// on [`SingleLineField::needs_representability_check`].
pub(crate) fn preserved_single_line_field(
    prev: &str,
    field: &str,
    normalize: impl Fn(&str) -> String,
) -> SingleLineField {
    let normalized = normalize(field);
    let preserved = normalized == normalize(prev);
    SingleLineField {
        stored: if preserved {
            prev.to_string()
        } else {
            normalized.clone()
        },
        normalized,
        preserved,
    }
}

/// [`preserved_single_line_field`] for a plain single-line field.
pub(crate) fn preserved_text_field(prev: &str, field: &str) -> SingleLineField {
    preserved_single_line_field(prev, field, single_line_text)
}

/// [`preserved_text_field`] for a window-caption / process-name
/// combo field, additionally undoing the regex-off preselect
/// sync when regex mode is switched on in the same edit.
///
/// With regex off the combo preselects case-insensitively (see
/// [`window_combo_index_for_text`]) and syncs its text from the
/// preselected index, so opening the dialog on a stored
/// `report \d` beside a listed `Report \D` already shows the
/// listed spelling. That rewrite is behaviour-equivalent while
/// regex stays off, but toggling the regex checkbox after open
/// then made an otherwise untouched OK store the listed
/// spelling as the pattern — flipping escape-letter case
/// (`\d` digit vs `\D` non-digit), and for process names the
/// case-sensitive pattern itself. When regex is newly enabled
/// and the field differs from the stored value only by letter
/// case (the preselect's own fold), the stored spelling wins,
/// like the normalised-spelling rule in
/// [`preserved_single_line_field`]: a case-only edit in the
/// same session is indistinguishable from the preselect sync.
/// Editing the case after reopening (regex already on, exact
/// preselect) still stores the edited spelling, as does any
/// genuinely different text. `normalized` reports the stored
/// spelling so the representability rejects still run for the
/// value actually stored under the now-non-default regex flag.
pub(crate) fn preserved_caption_field(
    prev: &str,
    field: &str,
    prev_treat_as_regex: bool,
    treat_as_regex: bool,
) -> SingleLineField {
    let resolved = preserved_text_field(prev, field);
    if !prev_treat_as_regex
        && treat_as_regex
        && !resolved.preserved
        && resolved.normalized.to_lowercase() == single_line_text(prev).to_lowercase()
    {
        return SingleLineField {
            stored: prev.to_string(),
            normalized: prev.to_string(),
            preserved: true,
        };
    }
    resolved
}

/// [`preserved_single_line_field`] for a path field.
pub(crate) fn preserved_path_field(prev: &str, field: &str) -> SingleLineField {
    preserved_single_line_field(prev, field, path_field_text)
}

/// [`preserved_single_line_field`] for a field stored trimmed.
pub(crate) fn preserved_trimmed_field(prev: &str, field: &str) -> SingleLineField {
    preserved_single_line_field(prev, field, |text| {
        single_line_text(text).trim().to_string()
    })
}

/// Whether a PRESERVED middle-field value ending in `" :"` is
/// carried exactly by the writer's sacrificial-tail form (the
/// following fields omitted at their load defaults, the line
/// ending in the `" :"` the loader strips). Such a value loads
/// from that form, so refusing it on an untouched OK trapped the
/// dialog; the representability rejects below still run for a
/// freshly typed spelling and whenever a sibling edit makes the
/// tail non-default, which would re-split the value on reload
/// (the OPEN FILE filename, which has no anchor before it).
pub(crate) fn raw_trailing_colon_preservable(stored: &str) -> bool {
    middle_field_needs_sacrificial_tail(stored)
}

/// Reject text a raw (non-escaped) `.mcr` field cannot represent.
///
/// The loader splits command lines on `" : "`. Escaped text fields
/// (TYPE TEXT, MESSAGE BOX, captions, SET CLIPBOARD text) write
/// `" :: "` and unescape on load, but the raw MIDDLE fields — OPEN
/// FILE filename, COPY FILE source (the raw LAST fields
/// whose loader re-joins the tail —
/// GOTO, PLAY MACRO, IF FILE EXISTS, DELETE FILE, COPY FILE
/// destination, OPEN WEBSITE, RASCONNECT, TYPE
/// DATE/ENVIRONMENT, SET CLIPBOARD prompt, RUN CSHARP code —
/// need no separator check:
/// the re-join carries an interior `" : "` and the writer's
/// sacrificial suffix carries a trailing `" :"` / lone `":"` and
/// shields a trailing NUL from the loader's line-boundary strip)
/// —
/// store `" :: "` literally (pinned by the raw-field fixtures), so
/// there is no escape to write: a stored `" : "` re-splits on
/// save/reload, truncating the value and shifting every field after
/// it. Escaping these fields now would change the meaning of
/// existing files whose values literally contain `" :: "` (a file
/// named `a :: b.txt` would load as `a : b.txt`), so the dialog
/// refuses the unrepresentable text up front instead of letting
/// save silently corrupt it. A trailing `" :"` is equally lossy in
/// a middle field with a written tail: it merges with the
/// following separator into an extra empty field, shifting every
/// field after it (a preserved one whose tail stays at its load
/// defaults is exempted by callers — the writer's sacrificial
/// form carries it; see [`raw_trailing_colon_preservable`]). A
/// lone `":"` re-splits to itself in a middle field and stays
/// accepted.
/// Callers pass the exact value that will be stored (after `single_line_text`/trim normalization, which can
/// itself create the separator from a pasted newline).
pub(crate) fn reject_field_separator(stored: &str) -> Result<(), DialogReject> {
    if stored.contains(" : ") || stored.ends_with(" :") {
        return Err(DialogReject::Message(
            "This text cannot contain \" : \" — the macro file format uses it to separate fields, so the text would be cut off when the macro is saved and reloaded. Please remove it.",
        ));
    }
    Ok(())
}

/// Reject a trailing NUL in the LABEL prefix payload: LABEL is
/// written raw at the end of its line with no sacrificial suffix
/// (the loader never strips or splits a prefix payload, so there
/// is nothing for a suffix to shield against), and the loader
/// strips NUL padding at line boundaries, so it would silently
/// vanish on save/reload (a lone NUL reloads as an empty label).
/// Every raw/escaped LAST field is shielded by the writer instead
/// and carries a trailing NUL exactly, so this check is LABEL-only
/// now (GOTO refuses a trailing NUL separately, as unmatchable).
/// A NUL anywhere else in the label round-trips and stays
/// accepted. Callers pass the exact value that will be stored,
/// after any trim normalization that could expose a trailing NUL
/// (`"abc\0 "` in a trimming dialog stores `"abc\0"`).
pub(crate) fn reject_trailing_nul(stored: &str) -> Result<(), DialogReject> {
    if stored.ends_with('\0') {
        return Err(DialogReject::Message(
            "This text cannot end with a NUL character — it would be lost when the macro is saved and reloaded. Please remove it.",
        ));
    }
    Ok(())
}

/// Whether `cmd`'s written line reloads as exactly the fields
/// `matches` accepts — the engine writer/loader round trip the
/// representability rejects below judge by, run on the real
/// command so the tail being stored (flag/prompt/compare/random)
/// is part of the verdict instead of a sentinel.
fn written_line_reloads_exact(
    cmd: &dyn MacroCommand,
    matches: impl Fn(&EditDialogFields) -> bool,
) -> bool {
    let line = cmd.to_line();
    openrecorder_engine::mcr::parse_commands(&format!("{line}\n")).is_ok_and(|cmds| {
        cmds.len() == 1
            && cmds[0]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .edit_dialog_fields()
                .is_some_and(|fields| matches(&fields))
    })
}

/// Reject REPEAT prompt text the raw middle field cannot
/// represent under the random tail being stored. The loader
/// anchors the random flag / upper limit to the last two fields
/// and re-joins the prompt between them, and a trailing `" :"`
/// merges its colon into the flag field (`prompt : : 1 : 5`
/// splits to `prompt`, `: 1`, `5`), which the loader returns to
/// the prompt — so an interior `" : "`, a trailing `" :"` (at
/// the sacrificial default tail and at a canonical one), and a
/// lone `":"` all round-trip exactly. What still corrupts is a
/// prompt whose first separator is followed by a flag-like
/// segment (`"How many : 1"`, `"x : 0 : 5"`, and the same with
/// a trailing colon, `"x : 1 : 5 :"`): the loader's positional
/// fields then already look like the random flag / upper limit
/// pair, so it resolves the line positionally — the prompt is
/// cut at the separator and the random mode flips to whatever
/// the prompt tail spelled. The same line could equally be a
/// canonical tail plus trailing extra fields, which the loader
/// deliberately ignores, so no parser rule can honour both
/// readings; like the other raw-field checks, the dialog
/// refuses the spelling up front. The verdict is the exact
/// write -> load round trip of a REPEAT carrying this prompt
/// and tail, so a near-miss the re-join carries (`"x : 1 :"`,
/// where the merged colon field breaks the positional pair)
/// stays accepted. Callers pass the exact value that will be
/// stored.
pub(crate) fn reject_repeat_prompt_unrepresentable(
    stored: &str,
    random_number_repeats: bool,
    random_repeats_upper_limit: i64,
) -> Result<(), DialogReject> {
    // No separator and no trailing colon: the prompt is one raw
    // field and reloads verbatim whatever the tail.
    if !stored.contains(" : ") && !stored.ends_with(" :") && !stored.contains(['\r', '\n']) {
        return Ok(());
    }
    let mut cmd = RepeatCommand::new();
    cmd.set_random_number_repeats(random_number_repeats);
    cmd.random_repeats_upper_limit = random_repeats_upper_limit;
    cmd.prompt_text = stored.to_string();
    let expected = RepeatDialogFields {
        repeat_count: 0,
        prompt_number_repeats: false,
        clipboard_number_repeats: false,
        prompt_text: stored.to_string(),
        random_number_repeats,
        random_repeats_upper_limit,
    };
    if written_line_reloads_exact(
        &cmd,
        |fields| matches!(fields, EditDialogFields::Repeat(f) if *f == expected),
    ) {
        Ok(())
    } else {
        Err(DialogReject::Message(
            "This text cannot contain \" : 0\" or \" : 1\" here — the macro file format would read that part as the repeat settings when the macro is saved and reloaded, cutting the text off and changing the repeat mode. Please change it (for example, write \"0/1\" or add a word after the colon).",
        ))
    }
}

/// Reject text an ESCAPED `.mcr` MIDDLE field (SET CLIPBOARD /
/// IF CLIPBOARD text; the escaped last fields TYPE TEXT,
/// MESSAGE BOX and IF MESSAGE use
/// [`reject_escaped_last_field_unrepresentable`]) cannot
/// represent under the tail being stored.
///
/// The escape chain handles the common cases (`" : "` writes as
/// `" :: "`, a line break as `"{#crlf#}"`), the loader returns
/// a trailing `" :"`'s merged colon to the text at a canonical
/// tail (the writer's sacrificial form carries it at the load
/// defaults), and for the overlapping `" : : "` the writer
/// searches the other encodings of the same text for one
/// verified to parse back with the flag tail intact — so
/// `"foo :"`, `"a : : b"` and `"a : : 1"` are all exact and
/// must be enterable. What still corrupts: a literal `" :: "`
/// with no exact encoding (a bare `"a :: b"` unescapes to
/// `"a : b"`), a literal `"{#crlf#}"` (read back as a line
/// break), and any spelling whose exact encoding the writer's
/// bounded search cannot reach. No alternative encoding exists
/// for those without changing what existing files containing
/// the spellings mean, so — like the raw-field checks above —
/// the dialog refuses them up front.
///
/// The verdict is the exact write -> load round trip of the
/// real command carrying this text and tail
/// ([`written_line_reloads_exact`]) instead of substring
/// matching against a sentinel: representability depends on
/// the tail actually stored (the SET CLIPBOARD prompt after
/// the flag, the IF CLIPBOARD NOT/compare pair), and a value
/// loaded from disk passes at its own tail, so this never
/// traps an unchanged command. Callers pass the exact value
/// that will be stored.
fn reject_clipboard_text_unrepresentable(
    stored: &str,
    cmd: &dyn MacroCommand,
    matches: impl Fn(&EditDialogFields) -> bool,
) -> Result<(), DialogReject> {
    if stored.contains("{#crlf#}") {
        return Err(DialogReject::Message(
            "This text cannot contain \"{#crlf#}\" — the macro file format uses that spelling to store a line break, so it would change when the macro is saved and reloaded. Please change it.",
        ));
    }
    // Fast path: the standard encoding is a single field that
    // unescapes back to the stored text, so the positional
    // flag field and the tail after it reload untouched.
    let escaped = openrecorder_engine::escape_text(stored);
    if !escaped.contains(" : ")
        && !escaped.ends_with(" :")
        && openrecorder_engine::unescape_text(&escaped) == stored
    {
        return Ok(());
    }
    if written_line_reloads_exact(cmd, matches) {
        Ok(())
    } else {
        Err(DialogReject::Message(
            "This text cannot be stored exactly — the macro file format uses \" :: \" to store \" : \", so this spelling would change or be cut off when the macro is saved and reloaded. Please remove one of the colons or the surrounding spaces.",
        ))
    }
}

/// [`reject_clipboard_text_unrepresentable`] for SET CLIPBOARD,
/// judged with the prompt text that will follow the flag.
pub(crate) fn reject_set_clipboard_text_unrepresentable(
    stored: &str,
    prompt_text: &str,
) -> Result<(), DialogReject> {
    let mut cmd = SetClipboardCommand::new(stored);
    cmd.prompt_text = prompt_text.to_string();
    let expected = SetClipboardDialogFields {
        text: stored.to_string(),
        prompt_for_value: false,
        prompt_text: prompt_text.to_string(),
    };
    reject_clipboard_text_unrepresentable(
        stored,
        &cmd,
        |fields| matches!(fields, EditDialogFields::SetClipboard(f) if *f == expected),
    )
}

/// [`reject_clipboard_text_unrepresentable`] for IF CLIPBOARD,
/// judged with the NOT/compare tail that will follow the text.
pub(crate) fn reject_if_clipboard_text_unrepresentable(
    stored: &str,
    not_equals: bool,
    compare_type: ClipboardCompareType,
) -> Result<(), DialogReject> {
    let cmd = IfClipboardCommand {
        compared_text: stored.to_string(),
        contains: compare_type == ClipboardCompareType::Contains,
        not_equals,
        compare_type,
    };
    let expected = IfClipDialogFields {
        compared_text: stored.to_string(),
        not_equals,
        contains: compare_type == ClipboardCompareType::Contains,
        compare_type,
    };
    reject_clipboard_text_unrepresentable(
        stored,
        &cmd,
        |fields| matches!(fields, EditDialogFields::IfClip(f) if *f == expected),
    )
}

/// The clipboard rejects above, for an escaped LAST
/// field whose loader re-joins the split tail before unescaping
/// (TYPE TEXT, MESSAGE BOX, IF MESSAGE). The re-join makes the
/// overlapping " : : " representable — it writes "a :: : b", splits
/// to ["a ::", "b"], and re-joins + unescapes back to "a : : b" —
/// so the round trip is simulated exactly as the loader performs
/// it (trailing-" :" strip, split, tail re-join, unescape) instead
/// of against a sentinel tail. A trailing " :" and a lone ":"
/// are representable now: the writer
/// (`escape_text_last_field`) appends a sacrificial " :" for the
/// loader's strip to consume, and the simulation below runs that
/// exact writer. A literal " :: " with no exact encoding (a bare
/// "a :: b") or "{#crlf#}" still corrupts and is refused; the
/// overlapping "a : : :: b" shape now writes an alternative
/// encoding ("a : :: :: b") the simulation accepts, so a loaded
/// value of that shape no longer traps an untouched OK. A
/// trailing NUL round-trips too: the writer
/// (`escape_text_last_field`, via `raw_last_field`) shields it
/// behind the sacrificial " :" suffix, so it is interior
/// payload rather than the line-boundary padding the loader
/// strips — the simulation below runs that exact writer, NUL
/// included. A value the writer itself produced always passes.
pub(crate) fn reject_escaped_last_field_unrepresentable(stored: &str) -> Result<(), DialogReject> {
    if stored.contains("{#crlf#}") {
        return Err(DialogReject::Message(
            "This text cannot contain \"{#crlf#}\" — the macro file format uses that spelling to store a line break, so it would change when the macro is saved and reloaded. Please change it.",
        ));
    }
    let escaped = openrecorder_engine::escape_text_last_field(stored);
    let line = format!("TEXT : {escaped}");
    let stripped = line.strip_suffix(" :").unwrap_or(&line);
    let fields: Vec<&str> = stripped.split(" : ").collect();
    let round_trips = fields.len() > 1
        && fields[1..]
            .join(" : ")
            .replace("{#crlf#}", "\r\n")
            .replace(" :: ", " : ")
            == stored;
    if round_trips {
        Ok(())
    } else {
        Err(DialogReject::Message(
            "This text cannot contain \" :: \" — the macro file format uses \" :: \" to store \" : \", so that spelling would change when the macro is saved and reloaded. Please remove one of the colons or the surrounding spaces.",
        ))
    }
}

/// Whether `text` carries a real line break: a `\n`, or a lone
/// `\r` not followed by the space the single-line editor
/// substitutes for `\n` in a pasted CRLF (that artefact collapses
/// to the one space in [`single_line_text`]).
pub(crate) fn text_has_line_break(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    loop {
        match chars.next() {
            None => break false,
            Some('\n') => break true,
            Some('\r') if chars.peek() != Some(&' ') => break true,
            Some(_) => {}
        }
    }
}

/// Reject a window caption / process name carrying a real line
/// break. A title or name picked from the combo can contain one
/// (the backends report them verbatim), but the macro file is
/// line-based and the caption escape has no line-break spelling,
/// so it cannot be stored exactly: [`single_line_text`] would
/// silently rewrite `\n` to a space and strip a lone `\r`, and
/// the stored pattern could then match a different window or
/// process than the one picked (for CLOSE WINDOW, close it; for
/// WAIT FOR WINDOW with timeout 0, wait forever). The one `\r`
/// spelling that stays accepted is the pasted-CRLF artefact —
/// `\r` plus the space the single-line editor substituted for
/// `\n` — which keeps collapsing to the one space. Callers skip
/// this for a preserved (untouched) stored value: that value is
/// already stored, and refusing it would trap an unrelated edit.
fn reject_name_line_break(
    text: &str,
    message: &'static str,
    focus: &'static str,
) -> Result<(), DialogReject> {
    if text_has_line_break(text) {
        return Err(DialogReject::MessageFocused {
            text: message,
            focus,
        });
    }
    Ok(())
}

/// [`reject_name_line_break`] for a window caption.
pub(crate) fn reject_caption_line_break(text: &str) -> Result<(), DialogReject> {
    reject_name_line_break(
        text,
        "This window title contains a line break, which the macro file format cannot store — the title would change when the macro is saved and reloaded. Please match part of the title instead, or use a regular expression with \\s for the line break.",
        "windows",
    )
}

/// [`reject_name_line_break`] for a process name.
pub(crate) fn reject_process_name_line_break(text: &str) -> Result<(), DialogReject> {
    reject_name_line_break(
        text,
        "This process name contains a line break, which the macro file format cannot store — the name would change when the macro is saved and reloaded. Please match part of the name instead, or use a regular expression with \\s for the line break.",
        "processes",
    )
}

/// [`reject_name_line_break`] for a file path. A file picked in
/// the browse dialog can carry a line break in its name (legal
/// on Unix), but no path field escapes one, so storing it would
/// name the mangled spelling's file instead — for DELETE FILE,
/// delete it. `focus` is the dialog's path-field key.
pub(crate) fn reject_path_line_break(text: &str, focus: &'static str) -> Result<(), DialogReject> {
    reject_name_line_break(
        text,
        "This path contains a line break, which the macro file format cannot store — the path would change when the macro is saved and reloaded, naming a different file. Please rename the file or choose a different one.",
        focus,
    )
}

/// [`reject_name_line_break`] for any other single-line field
/// (parameters, prompts, a date format, a label, a connection
/// name, a URL): the same silent rewrite would store a different
/// value than the one entered or picked. Callers gate this on
/// [`SingleLineField::needs_representability_check`] so a stored
/// break stays verbatim on an untouched OK, and trimmed fields
/// pass their trimmed text so a break the trim removes anyway
/// stays accepted like other padding.
pub(crate) fn reject_field_line_break(
    text: &str,
    message: &'static str,
    focus: &'static str,
) -> Result<(), DialogReject> {
    reject_name_line_break(text, message, focus)
}

/// Reject a literal NUL in a window caption / process name that
/// can never match, for the OPEN FILE / TYPE ENVIRONMENT reason
/// rather than a file-format one: as a middle field it
/// round-trips save/reload exactly (head, middle or tail), but
/// no window title or process name contains one, so the stored
/// caption could never match at playback — a WAIT FOR WINDOW
/// with timeout 0 would wait forever on an invisible paste
/// artefact. Unlike the spelling simulation in
/// [`reject_caption_unrepresentable`], this check runs even for
/// a preserved stored value: a caption carrying both a line
/// break and a NUL normalises differently from its stored
/// form, which used to skip the gated check and keep the
/// unmatchable value silently on an untouched OK (or an edit to
/// another field). A preserved line break alone stays accepted
/// — a real title can contain one. A regex that can match
/// without the NUL (alternation, grouped, optional or classed
/// spelling, like the escape spelling) stays accepted too;
/// see `caption_nul_can_never_match`.
pub(crate) fn reject_caption_nul(stored: &str, treat_as_regex: bool) -> Result<(), DialogReject> {
    if openrecorder_engine::command::caption_nul_can_never_match(stored, treat_as_regex) {
        return Err(DialogReject::Message(
            "This text cannot contain a NUL character — no window title or process name contains one, so it would never match when the macro plays. Please remove it.",
        ));
    }
    Ok(())
}

/// The fields a caption command writes after the title, for
/// [`reject_caption_unrepresentable`]: the loader anchors a
/// different tail per command family, so representability is
/// judged against the tail the dialog will actually store.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CaptionTail {
    /// CLOSE/SWITCH/IF WINDOW EXISTS/IN FOCUS, IF PROCESS
    /// EXISTS: the regex flag alone (sacrificial form at the
    /// flag-off default for a trailing `" :"`).
    Flag,
    /// MOVE WINDOW: flag/state/rect, always written in full.
    Move,
    /// WAIT FOR / WAIT FOR PROCESS: mode/timeout/flag
    /// (sacrificial form at the appear/0/off default).
    Wait { exists: bool, timeout_ms: i64 },
}

/// Reject a window caption / process name the `.mcr` title escape
/// cannot represent under the tail being stored. Titles escape
/// only `" : "` -> `" :: "` on write and unescape `" :: "` ->
/// `" : "` on load (`{#crlf#}` is literal here, unlike the text
/// fields above), and every title command carries fields after
/// the title, so it is always a middle field.
///
/// The loader anchors that tail to the last fields and re-joins
/// the title between, so the overlapping `" : : "` (`"a : : b"`
/// writes `"a :: : b"`, still carrying a raw separator) and a
/// trailing `" :"` (its colon merges into the following field,
/// which the loader returns to the title) now reload exact —
/// the dialog must not refuse what the engine round-trips. What
/// still corrupts: a literal `" :: "` (reads back as `" : "`,
/// matching a different window/process), and a title segment
/// that mimics the tail the loader anchors on (`"a : : 1"` for
/// the flag commands, `"a : : appear"` for WAIT), which resolves
/// positionally and truncates. No alternative encoding exists
/// without changing what existing files containing those
/// spellings mean, so the dialog refuses them up front, like
/// the checks above. (The anchoring itself is this engine's
/// preservation rule for hand-edited files; representability
/// here follows the engine's write -> load round trip, not a
/// purely positional split.)
///
/// The check simulates that exact round trip — writer form for
/// the stored tail (sacrificial at the load defaults, canonical
/// otherwise), the loader's trailing-`" :"` strip, split, tail
/// anchoring and unescape — instead of substring-matching, so
/// per-family mimics are judged correctly (`"a : : 1"` is exact
/// for WAIT, `"a : : appear"` for the flag commands). A title
/// loaded from disk passes, so it never traps an unchanged
/// command. Callers pass the exact value that will be stored.
///
/// A NUL is refused too (see [`reject_caption_nul`]).
pub(crate) fn reject_caption_unrepresentable(
    stored: &str,
    treat_as_regex: bool,
    tail: CaptionTail,
) -> Result<(), DialogReject> {
    reject_caption_nul(stored, treat_as_regex)?;
    let written = stored.replace(" : ", " :: ");
    let flag = if treat_as_regex { "1" } else { "0" };
    let round_trips = match tail {
        CaptionTail::Flag => {
            let line = if !treat_as_regex && middle_field_needs_sacrificial_tail(&written) {
                format!("CAPTION : {written} :")
            } else {
                format!("CAPTION : {written} : {flag}")
            };
            let fields = split_mcr_line(&line);
            matches!(parse_caption_flag_tail(&fields, 1), Some((caption, regex, _)) if caption == stored && regex == treat_as_regex)
        }
        CaptionTail::Move => {
            // Sentinel state/rect: anchoring only needs the
            // six-field tail to be flag + integers, and the
            // parsed tail must come back as written.
            let line = format!("MOVE WINDOW : {written} : {flag} : 0 : 10 : 20 : 300 : 200");
            let fields = split_mcr_line(&line);
            match parse_caption_flag_tail(&fields, 6) {
                Some((caption, regex, tail_start))
                    if caption == stored && regex == treat_as_regex =>
                {
                    // The state/rect the loader reads (from
                    // wherever it anchored) must be the sentinel
                    // tail, not title segments.
                    fields.len() > tail_start + 5
                        && fields[tail_start + 1..]
                            .iter()
                            .map(|f| f.parse::<i64>().ok())
                            .collect::<Vec<_>>()
                            == [Some(0), Some(10), Some(20), Some(300), Some(200)]
                }
                _ => false,
            }
        }
        CaptionTail::Wait { exists, timeout_ms } => {
            let line = if exists
                && timeout_ms == 0
                && !treat_as_regex
                && middle_field_needs_sacrificial_tail(&written)
            {
                format!("WAIT FOR : {written} :")
            } else {
                format!(
                    "WAIT FOR : {written} : {} : {timeout_ms} : {flag}",
                    if exists { "appear" } else { "disappear" }
                )
            };
            let fields = split_mcr_line(&line);
            match parse_wait_tail(&fields) {
                Some((caption, got_exists, got_ms, got_regex)) => {
                    caption == stored
                        && got_exists == exists
                        && got_regex == treat_as_regex
                        // A preserved negative timeout reloads as
                        // its magnitude (engine rule); that loss
                        // is not the caption's to refuse.
                        && (timeout_ms < 0 || got_ms == timeout_ms)
                }
                None => false,
            }
        }
    };
    if round_trips {
        Ok(())
    } else {
        Err(DialogReject::Message(
            "This text cannot be stored exactly — the macro file format uses \" :: \" to store \" : \", so a literal \" :: \", or \" : : \" followed by a value that looks like the following setting, would change when the macro is saved and reloaded. Please remove one of the colons or the surrounding spaces.",
        ))
    }
}

/// The loader's per-line field split: strip one trailing
/// `" :"` (the sacrificial ending), then split on `" : "`.
fn split_mcr_line(line: &str) -> Vec<&str> {
    line.strip_suffix(" :")
        .unwrap_or(line)
        .split(" : ")
        .collect()
}

/// Mirror of the engine's caption + regex-flag tail parse
/// (`caption_and_tail_start`): past the canonical length, a
/// non-flag positional segment with a canonical last-`tail_len`
/// tail anchors the tail there and re-joins the caption; a
/// `": 0"`/`": 1"` tail returns its colon to the caption.
/// Returns the caption, regex flag and where the tail starts,
/// or `None` for a line too
/// short to carry the caption (never for a writer line here).
fn parse_caption_flag_tail(fields: &[&str], tail_len: usize) -> Option<(String, bool, usize)> {
    let flag_like = |f: &str| matches!(f, "0" | "1");
    let colon_flag = |f: &str| match f {
        ": 0" => Some(false),
        ": 1" => Some(true),
        _ => None,
    };
    if fields.len() > 2 + tail_len {
        let start = fields.len() - tail_len;
        let positional = fields[2];
        let anchored_flag = if flag_like(fields[start]) {
            Some((fields[start] == "1", false))
        } else {
            colon_flag(fields[start]).map(|flag| (flag, true))
        };
        if !flag_like(positional)
            && colon_flag(positional).is_none()
            && anchored_flag.is_some()
            && fields[start + 1..].iter().all(|f| f.parse::<i64>().is_ok())
        {
            let (regex, colon) = anchored_flag.unwrap();
            let mut written = fields[1..start].join(" : ");
            if colon {
                written.push_str(" :");
            }
            return Some((written.replace(" :: ", " : "), regex, start));
        }
    }
    let caption = fields.get(1)?.replace(" :: ", " : ");
    let (caption, regex) = match fields.get(2).copied() {
        Some(": 0") => (format!("{caption} :"), false),
        Some(": 1") => (format!("{caption} :"), true),
        Some(f) => (caption, f == "1"),
        None => (caption, false),
    };
    Some((caption, regex, 2))
}

/// Mirror of the engine's WAIT tail parse (`wait_tail`):
/// sacrificial two-field form, tail anchoring past the
/// canonical length when the positional segment is not a mode,
/// and a merged `": appear"`/`": disappear"` colon returned to
/// the caption. The mode word matches ASCII-case-insensitively
/// with padding trimmed — including after the merged colon —
/// exactly as the engine reads hand-authored lines, so an
/// `Appear`/`APPEAR`/padded mode is not read back as disappear
/// here. Returns caption/exists/timeout/regex.
fn parse_wait_tail(fields: &[&str]) -> Option<(String, bool, i64, bool)> {
    if fields.len() == 2 && fields[1].ends_with(" :") {
        return Some((fields[1].replace(" :: ", " : "), true, 0, false));
    }
    let mode_of = |f: &str| -> Option<bool> {
        let f = f.trim();
        if f.eq_ignore_ascii_case("appear") {
            Some(true)
        } else if f.eq_ignore_ascii_case("disappear") {
            Some(false)
        } else {
            None
        }
    };
    let colon_mode_of = |f: &str| f.trim().strip_prefix(':').and_then(mode_of);
    let mode_like = |f: &str| mode_of(f).is_some() || colon_mode_of(f).is_some();
    let anchored = if fields.len() > 5
        && !mode_like(fields[2])
        && mode_like(fields[fields.len() - 3])
        && fields[fields.len() - 2].parse::<i64>().is_ok()
        && matches!(fields[fields.len() - 1], "0" | "1")
    {
        Some(fields.len() - 3)
    } else {
        None
    };
    let start = anchored.unwrap_or(2);
    let written_caption = if anchored.is_some() {
        fields[1..start].join(" : ")
    } else {
        fields.get(1)?.to_string()
    };
    let mode_field = *fields.get(start)?;
    let (caption, exists) = match colon_mode_of(mode_field) {
        Some(exists) => (
            format!("{} :", written_caption.replace(" :: ", " : ")),
            exists,
        ),
        // An unknown mode keeps the disappear fallback.
        None => (
            written_caption.replace(" :: ", " : "),
            mode_of(mode_field).unwrap_or(false),
        ),
    };
    let mut ms = 0i64;
    let mut regex = false;
    if let Some(Ok(v)) = fields.get(start + 1).map(|f| f.parse::<i64>()) {
        ms = v.saturating_abs();
        if let Some(f) = fields.get(start + 2) {
            regex = *f == "1";
        }
    }
    Some((caption, exists, ms, regex))
}

/// Reject OPEN FILE arguments the raw middle field cannot
/// represent under the filename/admin flag being stored.
///
/// Unlike the filename (a positional field with no anchor
/// before it — [`reject_field_separator`] still refuses
/// `" : "` there), the arguments are followed only by the
/// `0`/`1` run-as-administrator flag, and the loader anchors
/// that flag to the last field and re-joins the arguments
/// between, returning a merged trailing colon. So an interior
/// `" : "` (`--title a : b`) and a trailing `" :"` reload
/// exact and must be enterable. What still corrupts is a
/// segment mimicking the flag (`"x : 1"`, `"x : : 1"`): it
/// resolves positionally, truncating the arguments and
/// flipping the flag. The check simulates the exact writer
/// form (sacrificial at the admin-off default, canonical
/// otherwise) -> loader strip/split/anchor round trip for the
/// whole line, filename included, instead of substring-matching.
pub(crate) fn reject_open_file_arguments_unrepresentable(
    filename: &str,
    arguments: &str,
    run_as_administrator: bool,
) -> Result<(), DialogReject> {
    let line = if !run_as_administrator
        && middle_field_needs_sacrificial_tail(arguments)
        && !filename.contains(" : ")
        && !filename.ends_with(" :")
    {
        format!("OPEN FILE : {filename} : {arguments} :")
    } else if arguments.is_empty()
        && !run_as_administrator
        && middle_field_needs_sacrificial_tail(filename)
    {
        format!("OPEN FILE : {filename} :")
    } else {
        format!(
            "OPEN FILE : {filename} : {arguments} : {}",
            if run_as_administrator { "1" } else { "0" }
        )
    };
    let fields = split_mcr_line(&line);
    let flag_like = |f: &str| matches!(f, "0" | "1");
    let colon_flag = |f: &str| match f {
        ": 0" => Some(false),
        ": 1" => Some(true),
        _ => None,
    };
    let last = fields[fields.len() - 1];
    let (got_arguments, got_admin) = if fields.len() == 4 && colon_flag(last).is_some() {
        (format!("{} :", fields[2]), colon_flag(last).unwrap())
    } else if fields.len() > 4
        && !flag_like(fields[3])
        && colon_flag(fields[3]).is_none()
        && (flag_like(last) || colon_flag(last).is_some())
    {
        let mut got = fields[2..fields.len() - 1].join(" : ");
        if colon_flag(last).is_some() {
            got.push_str(" :");
        }
        (got, colon_flag(last).unwrap_or(last == "1"))
    } else {
        (
            fields.get(2).copied().unwrap_or("").to_string(),
            fields.get(3).is_some_and(|f| *f == "1"),
        )
    };
    if fields.get(1).copied() == Some(filename)
        && got_arguments == arguments
        && got_admin == run_as_administrator
    {
        Ok(())
    } else {
        Err(DialogReject::Message(
            "This text cannot contain \" : 0\" or \" : 1\" here — the macro file format would read that part as the run-as-administrator setting when the macro is saved and reloaded, cutting the arguments off. Please change it (for example, add a word after the colon).",
        ))
    }
}

/// Reject a caption/process pattern the user just switched to (or
/// edited into) "treat as regular expression" form that can never
/// match: an invalid pattern, or one using syntax the engine cannot
/// evaluate, makes every playback check silently report "not found"
/// — a WAIT with timeout 0 then waits forever on a typo like `[`.
/// Validation compiles through the engine's own user-regex path, so
/// the dialect checked here is exactly the one playback uses
/// (window captions case-insensitively, process names
/// case-sensitively after the playback `.exe`-suffix strip).
///
/// An UNCHANGED stored pattern passes even when unmatchable: a macro
/// loaded from disk may carry one deliberately (its condition simply
/// never fires), and editing e.g. only the timeout must not trap the
/// dialog until the pattern is rewritten or regex mode is switched
/// off, which would change the matching semantics.
pub(crate) fn reject_unmatchable_regex(
    stored: &str,
    treat_as_regex: bool,
    prev_stored: &str,
    prev_treat_as_regex: bool,
    process_name: bool,
    focus: &'static str,
) -> Result<(), DialogReject> {
    if !treat_as_regex || (prev_treat_as_regex && stored == prev_stored) {
        return Ok(());
    }
    // Playback strips one trailing ".exe" (case-insensitive) from a
    // process name before compiling it as a regex, so validate the
    // stripped form: "foo[.exe" is the invalid pattern "foo[", while
    // a suffix-only difference must not false-reject.
    let pattern = if process_name {
        match stored.get(stored.len().saturating_sub(4)..) {
            Some(suffix) if suffix.eq_ignore_ascii_case(".exe") => &stored[..stored.len() - 4],
            _ => stored,
        }
    } else {
        stored
    };
    use openrecorder_engine::dotnet_regex::{compile_user_regex, UserRegex};
    match compile_user_regex(pattern, !process_name) {
        UserRegex::Ready(_) | UserRegex::Fancy(_) | UserRegex::Balancing(_) => Ok(()),
        UserRegex::Invalid(_) | UserRegex::UnsupportedDotNet(_) => {
            Err(DialogReject::MessageFocused {
                text: "Enter a valid regular expression please — this pattern would never match. Fix it or uncheck \"Treat the above as a Regular Expression\".",
                focus,
            })
        }
    }
}

/// Normalize a multiline editor's text to CRLF line endings — the
/// specified multiline `TextBox.Text` always returns CRLF, whatever
/// was typed or pasted. Slint returns LF for typed/pasted lines (and
/// may keep a lone `\r` from a CR-only paste), while a macro loaded
/// from disk carries CRLF (the `.mcr` `{#crlf#}` unescape) — without
/// this, freshly typed text differed in memory from the same text
/// after save/reload (TYPE TEXT/SET CLIPBOARD payloads, IF CLIPBOARD
/// comparison), and a lone `\r` was silently dropped by `to_line`,
/// joining two lines.
pub(crate) fn multiline_text(text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_string();
    }
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

/// the desktop UI NumericUpDown can never hold invalid text; the free-text
/// port parses on commit. `Ok` is clamped to the control's
/// Minimum/Maximum, `Err` keeps the dialog open. The C# reads
/// `(int)numX.Value` — decimal input truncates toward zero.
fn parse_num(text: &str) -> Option<i64> {
    openrecorder_engine::parse_updown_decimal(text).map(|v| v.trunc() as i64)
}

pub(crate) fn parse_clamped(
    text: &str,
    min: i64,
    max: i64,
    field: &'static str,
) -> Result<i64, DialogReject> {
    parse_num(text)
        .map(|v| v.clamp(min, max))
        .ok_or(DialogReject::InvalidNumber(field))
}

/// [`parse_clamped`] for a field whose minimum is 0 and where 0
/// is a deliberate value in its own right (no delay, no
/// coordinate randomization, near-exact image tolerance): a
/// typed negative — or a fraction in (0, 1) that truncates to
/// 0 — rejects like garbage instead of silently clamping/
/// truncating into that 0. An explicit 0 still applies, a
/// fraction at or above 1 still truncates, and over-max still
/// clamps. Same rule the WAIT timeout and bulk delay apply.
pub(crate) fn parse_clamped_zero_is_value(
    text: &str,
    max: i64,
    field: &'static str,
) -> Result<i64, DialogReject> {
    openrecorder_engine::parse_updown_decimal(text)
        .filter(|v| *v == 0.0 || *v >= 1.0)
        .map(|v| v.trunc().clamp(0.0, max as f64) as i64)
        .ok_or(DialogReject::InvalidNumber(field))
}

fn notify_reject(hooks: &EditDialogHooks, reject: &DialogReject) {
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

struct DialogSession {
    finished: bool,
    on_closed: Option<Box<dyn FnOnce(DialogOutcome)>>,
}

/// Whether this dialog already closed (OK/Cancel/native X). Every
/// callback that mutates the command or other app state must check
/// this first: the forms are modeless, so a queued second event can
/// arrive after the first close hid the window — `finish_dialog`
/// alone only single-shots the `on_closed` bookkeeping, which runs
/// AFTER an OK handler has already re-applied its draft (a queued OK
/// after Cancel would commit an edit the user just cancelled, and a
/// queued F3 would re-hide the main window with no dialog left to
/// restore it). A validation-rejected OK never finishes the session,
/// so retries stay live.
fn session_finished(session: &Rc<RefCell<DialogSession>>) -> bool {
    session.borrow().finished
}

/// Hide the window and report the outcome exactly once (OK after a
/// successful `SaveCommand`, or Cancel).
fn finish_dialog<C: ComponentHandle>(
    weak: &slint::Weak<C>,
    session: &Rc<RefCell<DialogSession>>,
    outcome: DialogOutcome,
) {
    let cb = {
        let mut s = session.borrow_mut();
        if s.finished {
            return;
        }
        s.finished = true;
        s.on_closed.take()
    };
    // Run the close callback (hotkey resume + pending-dialog heal)
    // BEFORE `hide()`: a `hide` panic must not skip `finish_edit`'s
    // `resume_main_hotkeys`, which would latch `hotkeys_suspended` and
    // leave every edit/menu action dead. The callback only mutates
    // state — it never reads the window.
    if let Some(cb) = cb {
        cb(outcome);
    }
    if let Some(f) = weak.upgrade() {
        let _ = f.hide();
    }
}

fn string_model(items: Vec<String>) -> ModelRc<SharedString> {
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
/// unrelated entry now sits at that position.
fn combo_index_for_text(items: &[String], text: &str) -> i32 {
    items
        .iter()
        .position(|t| t.to_lowercase() == text.to_lowercase())
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// Preselect index for a process-name combo (WAIT FOR PROCESS /
/// IF PROCESS EXISTS). The combo syncs its text from the
/// preselected index, so the match rule decides whether opening
/// the dialog (or refreshing the list) rewrites the stored
/// spelling to the listed one. In regex mode that rewrite changes
/// playback: the process matcher compiles the pattern
/// case-sensitively, so a stored `notepad` beside a listed
/// `Notepad` substring-matches different process names than the
/// listed spelling would. Preselect only an exact spelling then;
/// explicitly picking the listed item still stores it. With regex
/// off, playback matching is case-insensitive (exact-name fold
/// plus the wildcard matcher), so the case-insensitive preselect
/// is behaviour-equivalent and stays; toggling regex on after
/// open restores the stored spelling at apply time (see
/// [`preserved_caption_field`]).
pub(crate) fn process_combo_index_for_text(
    items: &[String],
    text: &str,
    treat_as_regex: bool,
) -> i32 {
    if treat_as_regex {
        items
            .iter()
            .position(|t| t == text)
            .map(|i| i as i32)
            .unwrap_or(-1)
    } else {
        combo_index_for_text(items, text)
    }
}

/// Preselect index for a window-title combo (WAIT FOR WINDOW /
/// CLOSE / SWITCH / MOVE WINDOW, IF WINDOW EXISTS / IN FOCUS).
/// The combo syncs its text from the preselected index, so the
/// match rule decides whether opening the dialog (or refreshing
/// the list) rewrites the stored spelling to the listed one.
/// Window-caption regex compiles case-insensitively, but that
/// folding covers literal letters only: escape-letter case is
/// syntax (`\d` digit vs `\D` non-digit, `\b` vs `\B`, `\A` vs
/// `\a`, `\p{Lu}` vs `\p{lu}`), and an inline `(?-i)` group makes
/// even literal case significant. A stored `report \d` beside a
/// listed `Report \D` therefore matches different titles than
/// the listed spelling, so the case-insensitive preselect would
/// silently flip the pattern on an untouched OK. Preselect only
/// an exact spelling in regex mode; explicitly picking the
/// listed item still stores it. With regex off, playback
/// matching is case-insensitive (exact-title fold plus the
/// wildcard matcher, escapes read as literal text), so the
/// case-insensitive preselect is behaviour-equivalent and stays;
/// toggling regex on after open restores the stored spelling at
/// apply time (see [`preserved_caption_field`]).
pub(crate) fn window_combo_index_for_text(
    items: &[String],
    text: &str,
    treat_as_regex: bool,
) -> i32 {
    if treat_as_regex {
        items
            .iter()
            .position(|t| t == text)
            .map(|i| i as i32)
            .unwrap_or(-1)
    } else {
        combo_index_for_text(items, text)
    }
}

/// Refresh-time preselect for a process-name combo. Stricter
/// than [`process_combo_index_for_text`] on the current checkbox
/// alone: a dialog that loaded in regex mode keeps the exact
/// preselect on refresh even while the checkbox is toggled off,
/// so refreshing mid-cycle cannot sync the field to a listed
/// case-variant spelling that toggling back on would then store
/// as the (case-sensitive) pattern. A dialog that loaded with
/// regex off keeps the case-insensitive preselect; toggling
/// regex on afterwards restores the stored spelling at apply
/// time (see [`preserved_caption_field`]).
pub(crate) fn process_combo_refresh_index(
    items: &[String],
    text: &str,
    loaded_treat_as_regex: bool,
    treat_as_regex: bool,
) -> i32 {
    process_combo_index_for_text(items, text, loaded_treat_as_regex || treat_as_regex)
}

/// Refresh-time preselect for a window-title combo; the
/// window-caption counterpart of [`process_combo_refresh_index`].
/// Without it, load regex-on (`report \d` beside a listed
/// `Report \D`, exact preselect, field untouched), toggle
/// regex off, refresh (case-insensitive preselect syncs the
/// field to the listed spelling), toggle back on and OK stored
/// the listed spelling as the pattern — the apply-time restore
/// only covers regex newly enabled against the stored flag.
pub(crate) fn window_combo_refresh_index(
    items: &[String],
    text: &str,
    loaded_treat_as_regex: bool,
    treat_as_regex: bool,
) -> i32 {
    window_combo_index_for_text(items, text, loaded_treat_as_regex || treat_as_regex)
}

// ===========================================================================
// EditMouseForm
// ===========================================================================

/// `cmbEventType.Items` verbatim (`Items.AddRange`, 11 entries).
/// Must stay in sync with `values:` in `edit1_mouse.slint`.
pub const MOUSE_EVENT_NAMES: [&str; 11] = [
    "Click",
    "RightClick",
    "Move",
    "LeftButtonDown",
    "LeftButtonUp",
    "RightButtonDown",
    "RightButtonUp",
    "MiddleButtonDown",
    "MiddleButtonUp",
    "Wheel",
    "HorizontalWheel",
];

// txWheelDelta ±1000, numRandomize default 0..=100. The X/Y designer
// bound was ±10000, which cannot represent a point on a far monitor
// (three 4K displays span past x=11520): recording produced such
// coordinates, but opening this dialog clamped them and a no-op OK
// silently moved the click. Widened to ±100000 like the other
// coordinate fields (rect edges, move-window, pixel X/Y); the
// `.slint` spins carry the same min/max so their text sync does not
// rewrite the displayed value.
const MOUSE_XY_MAX: i64 = 100_000;
const WHEEL_DELTA_MAX: i64 = 1_000;
const RANDOMIZE_MAX: i64 = 100;

/// `EditMouseForm` field state — mirrors the `.slint` in-out properties.
#[derive(Debug, Clone, PartialEq)]
pub struct MouseDraft {
    pub event_text: String,
    pub event_index: i32,
    pub x_text: String,
    pub y_text: String,
    pub wheel_delta_text: String,
    /// 0 absolute / 1 relative-to-window / 2 offset-to-previous-position.
    pub coords_mode: i32,
    pub use_current_coords: bool,
    pub randomize_text: String,
}

impl MouseDraft {
    /// `EditMouseForm_Load` — snapshot the command's editable fields.
    /// NumericUpDown `.Value` assignments clamp to the control bounds,
    /// mirrored here.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Mouse(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        let event_name = f.mouse_event_code.name();
        Some(Self {
            event_index: MOUSE_EVENT_NAMES
                .iter()
                .position(|n| event_name == *n)
                .map(|i| i as i32)
                .unwrap_or(-1),
            event_text: event_name,
            x_text: (f.mouse_x as i64)
                .clamp(-MOUSE_XY_MAX, MOUSE_XY_MAX)
                .to_string(),
            y_text: (f.mouse_y as i64)
                .clamp(-MOUSE_XY_MAX, MOUSE_XY_MAX)
                .to_string(),
            wheel_delta_text: (f.wheel_delta as i64)
                .clamp(-WHEEL_DELTA_MAX, WHEEL_DELTA_MAX)
                .to_string(),
            coords_mode: match f.coordinates_mode {
                CoordinatesMode::Absolute => 0,
                CoordinatesMode::RelativeToForegroundWnd => 1,
                CoordinatesMode::RelativeToCurrentMousePosition => 2,
            },
            use_current_coords: f.use_current_position_ignore_xy,
            randomize_text: (f.randomize_coordinates_by as i64)
                .clamp(0, RANDOMIZE_MAX)
                .to_string(),
        })
    }

    /// `SaveCommand` — validate and write back through the engine
    /// accessor. `WheelDelta` is overwritten for `Wheel` and
    /// `HorizontalWheel` (the events that enable the delta box).
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Mouse(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // The event combo is editable: an unknown name used to fall
        // through `from_event_name`'s catch arm and silently store
        // LeftButtonDown (a press with no release) for a typo like
        // "Clik". Reject anything that is not a known event name, a
        // numeric discriminant, or a comma list of those (the forms
        // `Enum.Parse` genuinely accepts).
        if !self.event_text.split(',').all(|part| {
            let part = part.trim();
            part.parse::<i32>().is_ok()
                || MOUSE_EVENT_NAMES
                    .iter()
                    .any(|name| part.eq_ignore_ascii_case(name))
        }) {
            return Err(DialogReject::Message("Enter a valid mouse event please"));
        }
        // Resolve the event first: equivalent forms the editable
        // combo accepts (" Wheel ", the numeric discriminant "522",
        // a comma list OR-ing to Wheel) must save the delta too —
        // keying on the exact text "Wheel" silently kept the old
        // delta for those. `HorizontalWheel` saves its delta too:
        // the box is enabled for it and playback injects it.
        let mouse_event_code = MouseEventCodes::from_event_name(&self.event_text)
            .map_err(|_| DialogReject::InvalidNumber("Event"))?;
        // Stored wheel/randomize values past the field bounds (the
        // loader accepts the full i32 range and playback uses them
        // verbatim) load clamped for display; a field still holding
        // exactly that clamped text was not edited, so keep the
        // stored value instead of silently rewriting it to the
        // bound on an untouched OK or a sibling edit. Edited text
        // (including a typed out-of-bound value on a fresh insert,
        // whose stored value is in range) parse-and-clamps as
        // before. Same rule as the X/Y coordinates below.
        let resolve_bounded = |text: &str, stored: i32, min: i64, max: i64, field| {
            if (stored as i64) < min || (stored as i64) > max {
                if text == (stored as i64).clamp(min, max).to_string() {
                    return Ok(stored);
                }
            }
            parse_clamped(text, min, max, field).map(|v| v as i32)
        };
        // Randomize 0 is the deliberate exact-coordinate value,
        // so edited text goes through the zero-is-value rule
        // instead of the plain clamp (a typed negative or a
        // sub-1 fraction silently dropped the randomization);
        // an untouched out-of-range stored amount still survives
        // via its clamped display text, as above.
        let resolve_randomize = |text: &str, stored: i32| {
            if !(0..=RANDOMIZE_MAX).contains(&(stored as i64))
                && text == (stored as i64).clamp(0, RANDOMIZE_MAX).to_string()
            {
                return Ok(stored);
            }
            parse_clamped_zero_is_value(text, RANDOMIZE_MAX, "Randomize").map(|v| v as i32)
        };
        let wheel_delta = if matches!(
            mouse_event_code,
            MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel
        ) {
            let delta = resolve_bounded(
                &self.wheel_delta_text,
                prev.wheel_delta,
                -WHEEL_DELTA_MAX,
                WHEEL_DELTA_MAX,
                "Wheel",
            )?;
            // A zero delta injects a zero scroll at playback —
            // the whole command does nothing, like the
            // INCREMENT CLIPBOARD 0 and MOVE WINDOW zero size
            // the other dialogs refuse. Reject a typed 0 (or a
            // sub-1 fraction truncating to it) and switching to
            // a wheel event while the stored delta is still the
            // 0 default. A stored wheel command already carrying
            // delta 0 stays saveable while the field is
            // untouched, like a stored INCREMENT CLIPBOARD 0, so
            // a sibling edit is not trapped.
            let untouched_stored_zero = prev.wheel_delta == 0
                && matches!(
                    prev.mouse_event_code,
                    MouseEventCodes::Wheel | MouseEventCodes::HorizontalWheel
                )
                && self.wheel_delta_text == "0";
            if delta == 0 && !untouched_stored_zero {
                return Err(DialogReject::Message("Enter a valid wheel delta please"));
            }
            delta
        } else {
            prev.wheel_delta
        };
        // C# checks `rbAbsolute.Checked`/`rbRelativeToWnd`/`rbRelativeToCurr`
        // in order and leaves CoordinatesMode alone when none is checked.
        let coordinates_mode = match self.coords_mode {
            0 => CoordinatesMode::Absolute,
            1 => CoordinatesMode::RelativeToForegroundWnd,
            2 => CoordinatesMode::RelativeToCurrentMousePosition,
            _ => prev.coordinates_mode,
        };
        // Audit E4: X/Y are disabled while "ignore coordinates" is
        // checked, so unparseable leftover text there must not trap OK
        // (the user cannot edit a disabled field to fix it). Keep the
        // previously stored coordinates, like a NumericUpDown whose
        // Value never took the invalid text. Enabled fields still
        // reject garbage.
        //
        // The same preservation covers a stored coordinate outside
        // the field bound: load shows it clamped, so an untouched
        // field still holds exactly that clamped text and a no-op OK
        // (or OK with the fields disabled under "ignore coordinates",
        // where the user cannot correct the displayed value at all)
        // must not silently rewrite the stored coordinate to the
        // bound — playback and the saved line keep the original
        // point, and unchecking "ignore" later still shows it. Any
        // edited text (including a typed out-of-bound value) goes
        // through the usual parse-and-clamp.
        let resolve_coord = |text: &str, stored: i32, field: &'static str| {
            if (stored as i64).abs() > MOUSE_XY_MAX
                && text
                    == (stored as i64)
                        .clamp(-MOUSE_XY_MAX, MOUSE_XY_MAX)
                        .to_string()
            {
                return Ok(stored);
            }
            match parse_clamped(text, -MOUSE_XY_MAX, MOUSE_XY_MAX, field) {
                Ok(v) => Ok(v as i32),
                Err(_) if self.use_current_coords => Ok(stored),
                Err(e) => Err(e),
            }
        };
        let mouse_x = resolve_coord(&self.x_text, prev.mouse_x, "X")?;
        let mouse_y = resolve_coord(&self.y_text, prev.mouse_y, "Y")?;
        let fields = MouseDialogFields {
            mouse_x,
            mouse_y,
            // `GetMouseCodeByEventName` — unknown names were rejected
            // above instead of taking the catch arm to LeftButtonDown.
            // The only `Err` left is an out-of-i32-range
            // numeric, which is an `OverflowException` the specified does NOT
            // catch (dialog crash) — rejecting is the closest
            // representable behavior.
            mouse_event_code,
            wheel_delta,
            // A Move that ignores its coordinates does nothing at
            // playback, so switching another event to Move clears
            // a checked ignore box carried over from that event
            // (X/Y stayed disabled with it); the coordinates above
            // already fell back to the stored ones when their
            // disabled fields held unparseable text. A stored
            // Move that already carries the flag is different:
            // the dialog shows the box checked and keeps it
            // uncheckable, so while it stays checked an untouched
            // OK (or a sibling-only edit) keeps the stored flag
            // instead of silently turning the inert command into
            // a real cursor move. Explicitly unchecking it still
            // clears the flag.
            use_current_position_ignore_xy: self.use_current_coords
                && (mouse_event_code != MouseEventCodes::Move
                    || prev.mouse_event_code == MouseEventCodes::Move),
            coordinates_mode,
            randomize_coordinates_by: resolve_randomize(
                &self.randomize_text,
                prev.randomize_coordinates_by,
            )?,
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::Mouse(fields));
        Ok(())
    }

    pub fn from_form(form: &EditMouseForm) -> Self {
        Self {
            event_text: form.get_event_text().to_string(),
            event_index: form.get_event_index(),
            x_text: form.get_x_text().to_string(),
            y_text: form.get_y_text().to_string(),
            wheel_delta_text: form.get_wheel_delta_text().to_string(),
            coords_mode: form.get_coords_mode(),
            use_current_coords: form.get_use_current_coords(),
            randomize_text: form.get_randomize_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditMouseForm) {
        form.set_event_text(self.event_text.as_str().into());
        form.set_event_index(self.event_index);
        form.set_x_text(self.x_text.as_str().into());
        form.set_y_text(self.y_text.as_str().into());
        form.set_wheel_delta_text(self.wheel_delta_text.as_str().into());
        form.set_coords_mode(self.coords_mode);
        form.set_use_current_coords(self.use_current_coords);
        form.set_randomize_text(self.randomize_text.as_str().into());
    }
}

/// `timer1_Tick` — refresh the lblX/lblY live cursor readout.
pub fn mouse_poll_cursor(form: &EditMouseForm, host: &dyn PlatformHost) {
    if let Some((x, y)) = host.get_cursor_pos() {
        form.set_cursor_x(x.to_string().as_str().into());
        form.set_cursor_y(y.to_string().as_str().into());
    }
}

/// `EditMouseForm_KeyUp` F2 — write the cursor position into X/Y,
/// clamped like the NumericUpDowns.
pub fn mouse_capture_position(draft: &mut MouseDraft, host: &dyn PlatformHost) {
    if let Some((x, y)) = host.get_cursor_pos() {
        draft.x_text = (x as i64).clamp(-MOUSE_XY_MAX, MOUSE_XY_MAX).to_string();
        draft.y_text = (y as i64).clamp(-MOUSE_XY_MAX, MOUSE_XY_MAX).to_string();
    }
}

/// `lnkRelativeCurrHelp`/`lblRandomizeHelp` `LinkClicked` — the verbatim
/// `MessageBox.Show` bodies keyed by the `field-help` argument.
pub fn mouse_help_text(key: &str) -> &'static str {
    match key {
        "relative-curr" => "When checked - the coordinates describe a cursor SHIFT against its previous position.\r\n\r\nIt means: 'Move the mouse by X and Y pixels from ITS PREVIOUS LOCATION'",
        "randomize" => "Macro Recorder will add a random shift to the above coordinates (in pixels).\r\n\r\nFor example, if you set this to '5' - the position will be moved\r\nleft/right/up or down by a random number of pixels from 0 to 5",
        _ => "",
    }
}

// ===========================================================================
// EditKeyboardForm
// ===========================================================================

/// `cmbKeys.Items` verbatim — 112 entries, index 0 is the keycode-entry
/// sentinel. Must stay in sync with `values:` in `edit1_keyboard.slint`.
pub const KEY_NAMES: [&str; 112] = [
    "key by keycode...",
    "Back",
    "Tab",
    "Clear",
    "Enter",
    "ShiftLeft",
    "ControlLeft",
    "ShiftRight",
    "ControlRight",
    "AltLeft",
    "AltRight",
    "Menu",
    "Pause",
    "Capital",
    "Escape",
    "Space",
    "PageUP",
    "PageDOWN",
    "End",
    "Home",
    "Left",
    "Up",
    "Right",
    "Down",
    "Select",
    "Print",
    "Execute",
    "Snapshot",
    "Insert",
    "Delete",
    "Help",
    "D0",
    "D1",
    "D2",
    "D3",
    "D4",
    "D5",
    "D6",
    "D7",
    "D8",
    "D9",
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "LWindows",
    "RWindows",
    "Apps",
    "NumPad0",
    "NumPad1",
    "NumPad2",
    "NumPad3",
    "NumPad4",
    "NumPad5",
    "NumPad6",
    "NumPad7",
    "NumPad8",
    "NumPad9",
    "Multiply",
    "Add",
    "Separator",
    "Subtract",
    "Decimal",
    "Divide",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "F13",
    "F14",
    "F15",
    "F16",
    "F17",
    "F18",
    "F19",
    "F20",
    "F21",
    "F22",
    "F23",
    "F24",
    "NumLock",
    "Scroll",
];

const KEYCODE_ENTRY_INDEX: i32 = 0;
const KEY_EVENT_NAMES: [&str; 3] = ["KeyUp", "KeyDown", "KeyPress"];

/// `EditKeyboardForm` field state.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyboardDraft {
    pub event_text: String,
    pub event_index: i32,
    pub key_text: String,
    pub key_index: i32,
    pub keycode_text: String,
}

/// `KeyboardCommand.GetCodeByKey` is the engine's [`vk_by_key_name`]
/// (the `"KeyCode<n>"` escape + name table) — call it directly rather
/// than re-implementing: the engine version trims the tail like C#
/// `int.Parse` and handles the UTF-16 `Substring(7)` offset correctly.

/// Largest key code the keyboard editor's keycode field can show.
const KEYCODE_EDITABLE_MAX: i32 = 1000;

/// Why the keyboard editor refuses a stored KEYBOARD command, for the
/// message shown when opening the row would otherwise silently do
/// nothing (a hand-edited `KeyCode<n>` outside the keycode field's
/// range plays back as stored but cannot be shown — see
/// [`KeyboardDraft::load`]). `None` for a non-KEYBOARD command or an
/// editable value.
fn keyboard_editor_refusal(cmd: &dyn MacroCommand) -> Option<String> {
    let EditDialogFields::Keyboard(f) = cmd.edit_dialog_fields()? else {
        return None;
    };
    if (0..=KEYCODE_EDITABLE_MAX).contains(&f.key_code) {
        return None;
    }
    Some(format!(
        "This KEYBOARD command can't be opened in the keyboard editor: \
         its key code is {}, outside the range the editor can show \
         (0 to {KEYCODE_EDITABLE_MAX}). It plays back exactly as \
         stored. To change it, edit the macro file.",
        f.key_code
    ))
}

impl KeyboardDraft {
    /// `EditKeyboardForm_Load`: `GetKeyByCode` names containing
    /// `"KeyCode"` select index 0 and show the raw VK in textKeyCode;
    /// named keys fill the combo text (SelectedIndex = list position or
    /// -1 for `"none"`).
    ///
    /// A stored code on the keycode-entry path outside the field's
    /// 0..=1000 range refuses the draft instead of clamping: the
    /// loader and playback carry the stored code verbatim, so showing
    /// the clamped value would let a plain OK silently rewrite the
    /// command to a different key. The opener explains the refusal
    /// (see [`keyboard_editor_refusal`]), like the delay editor.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Keyboard(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        let name = key_name_by_vk(f.key_code);
        let (key_text, key_index, keycode_text) = if culture_contains(&name, "KeyCode") {
            if !(0..=KEYCODE_EDITABLE_MAX).contains(&f.key_code) {
                return None;
            }
            (
                KEY_NAMES[KEYCODE_ENTRY_INDEX as usize].to_string(),
                KEYCODE_ENTRY_INDEX,
                f.key_code.to_string(),
            )
        } else {
            let index = KEY_NAMES
                .iter()
                .position(|n| name == *n)
                .map(|i| i as i32)
                .unwrap_or(-1);
            // C# leaves textKeyCode at its NumericUpDown default (0).
            (name, index, "0".to_string())
        };
        let event_name = f.key_event_type.name();
        Some(Self {
            event_text: event_name.to_string(),
            event_index: KEY_EVENT_NAMES
                .iter()
                .position(|n| *n == event_name)
                .map(|i| i as i32)
                .unwrap_or(-1),
            key_text,
            key_index,
            keycode_text,
        })
    }

    /// `SaveCommand`: `SelectedIndex == 0` builds `"KeyCode" + value`,
    /// anything else uses the combo text verbatim.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        if !matches!(
            cmd.edit_dialog_fields(),
            Some(EditDialogFields::Keyboard(_))
        ) {
            return Err(DialogReject::WrongCommand);
        }
        let key = if self.key_index == KEYCODE_ENTRY_INDEX {
            // Not `parse_clamped`'s plain clamp: key code 0 is the
            // deliberate unbound value, so a typed negative — or a
            // fraction in (0, 1) that truncates to 0 — must reject
            // like garbage instead of silently storing an unbound
            // key (the combo-text "KeyCode-5" already rejects). An
            // explicit 0 still means unbound, and over-max still
            // clamps.
            let code = openrecorder_engine::parse_updown_decimal(&self.keycode_text)
                .filter(|v| *v == 0.0 || *v >= 1.0)
                .map(|v| v.trunc().clamp(0.0, KEYCODE_EDITABLE_MAX as f64) as i64)
                .ok_or(DialogReject::InvalidNumber("Key code"))?;
            format!("KeyCode{code}")
        } else {
            // Combo text may carry padding (paste/type-ahead); the
            // mouse combo trims too (" Wheel " is accepted there).
            self.key_text.trim().to_string()
        };
        // Both combos are editable: an unknown key name used to store
        // vk 0 and an unknown event silently became KeyUp, so a typo
        // saved a different command than the one on screen. Reject
        // instead. "none" (the load display for a stored vk 0; any
        // case, like the "None" the hotkey surfaces show and every
        // other key name here) and an explicit in-range
        // "KeyCode<n>" stay valid.
        let key_code = vk_by_key_name(&key);
        // Recognition through the lookup's own escape tail, so a
        // spelling it accepts for other codes (`\u{212A}eyCode5`)
        // is accepted for 0 too, while a collation-ignorable in
        // the prefix stays invalid like one in any other name.
        let typed_keycode =
            keycode_escape_tail(key.trim()).and_then(|tail| tail.trim().parse::<i32>().ok());
        if !(0..=1000).contains(&key_code)
            || (key_code == 0 && !is_unbound_key_name(&key) && typed_keycode != Some(0))
        {
            return Err(DialogReject::Message("Enter a valid key please"));
        }
        // Case-insensitive like the engine lookup below (and the
        // key names above): `Keyboard : A : keydown` loads as
        // KeyDown from disk, so typing that spelling here must
        // not reject. Unknown names still reject instead of
        // taking the lookup's KeyUp fallback.
        if !["KeyUp", "KeyDown", "KeyPress", "SystemKeyDown"]
            .iter()
            .any(|name| self.event_text.trim().eq_ignore_ascii_case(name))
        {
            return Err(DialogReject::Message("Enter a valid key event please"));
        }
        let fields = KeyboardDialogFields {
            key_code,
            key_event_type: KeyboardEventType::from_event_name(self.event_text.trim()),
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::Keyboard(fields));
        Ok(())
    }

    pub fn from_form(form: &EditKeyboardForm) -> Self {
        Self {
            event_text: form.get_event_text().to_string(),
            event_index: form.get_event_index(),
            key_text: form.get_key_text().to_string(),
            key_index: form.get_key_index(),
            keycode_text: form.get_keycode_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditKeyboardForm) {
        form.set_event_text(self.event_text.as_str().into());
        form.set_event_index(self.event_index);
        form.set_key_text(self.key_text.as_str().into());
        form.set_key_index(self.key_index);
        form.set_keycode_text(self.keycode_text.as_str().into());
    }
}

// ===========================================================================
// EditDelayForm
// ===========================================================================

/// The five synced delay fields — which one the user last edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelayField {
    Milliseconds,
    Hours,
    Minutes,
    Seconds,
    MillisecondsPart,
}

// tbHH has no designer Maximum (NumericUpDown default 100); tbMM/tbSS are
// 60, tbMSS 1000, tbMilliseconds 1e9, tbRandomizeMS 1e8.
const DELAY_MS_MAX: i64 = 1_000_000_000;
const DELAY_HH_MAX: i64 = 100;
const DELAY_MM_MAX: i64 = 60;
const DELAY_SS_MAX: i64 = 60;
const DELAY_MSS_MAX: i64 = 1_000;
const DELAY_RAND_MAX: i64 = 100_000_000;

/// `EditDelayForm` field state — all five delay fields are strings; the
/// Rust side performs the specified `ValueChanged`/`KeyUp` two-way sync.
#[derive(Debug, Clone, PartialEq)]
pub struct DelayDraft {
    pub ms_text: String,
    pub hh_text: String,
    pub mm_text: String,
    pub ss_text: String,
    pub mss_text: String,
    pub randomize: bool,
    pub randomize_ms_text: String,
}

/// `GetHHMMSSStringFromMilliseconds` — `(hh, mm, ss, mss)` from a
/// millisecond total. NOTE: the real `tbHH.Value = num3` THROWS when
/// hours exceed the default Maximum=100 — `DelayDraft::load` rejects
/// those stored values up front so this clamp only survives on the
/// interactive resync path (typing >100h into tbMilliseconds crashes
/// the specified behaviour; this implementation clamps instead — documented divergence).
pub fn delay_hms_from_ms(ms: i64) -> (i64, i64, i64, i64) {
    let ms = ms.clamp(0, DELAY_MS_MAX);
    let total_s = ms / 1000;
    let rem = total_s % 3600;
    (
        (total_s / 3600).min(DELAY_HH_MAX),
        rem / 60,
        rem % 60,
        ms % 1000,
    )
}

/// `GetMSFromHHMMSSInputs`.
pub fn delay_ms_from_hms(hh: i64, mm: i64, ss: i64, mss: i64) -> i64 {
    hh * 3_600_000 + mm * 60_000 + ss * 1_000 + mss
}

/// Which synced field differs between the last-synced `prev` and the
/// current form state. Exactly one field can differ in practice (a
/// single TextInput has focus); ties resolve to `Milliseconds` first,
/// then Hours/Minutes/Seconds/MillisecondsPart.
fn delay_changed_field(prev: &DelayDraft, cur: &DelayDraft) -> Option<DelayField> {
    let mut hms_diff = None;
    for (field, a, b) in [
        (DelayField::Hours, &prev.hh_text, &cur.hh_text),
        (DelayField::Minutes, &prev.mm_text, &cur.mm_text),
        (DelayField::Seconds, &prev.ss_text, &cur.ss_text),
        (DelayField::MillisecondsPart, &prev.mss_text, &cur.mss_text),
    ] {
        if a != b {
            hms_diff.get_or_insert(field);
        }
    }
    if cur.ms_text != prev.ms_text {
        Some(DelayField::Milliseconds)
    } else {
        hms_diff
    }
}

/// The `ValueChanged`/`KeyUp` pair: when the user edited one synced
/// field, rewrite the derived side. Unparseable input is left alone
/// (retried on the next poll; rejected on OK). Returns true when `cur`
/// was rewritten — the caller should write it back to the form.
pub fn delay_resync(cur: &mut DelayDraft, prev: &DelayDraft) -> bool {
    let Some(field) = delay_changed_field(prev, cur) else {
        return false;
    };
    // A negative or sub-1 fraction in any synced field would
    // clamp/truncate to the deliberate 0 (no delay / a zero
    // component): leave the text in place for OK to reject
    // (see `parse_clamped_zero_is_value`) instead of rewriting
    // it to a displayed "0" within one poll tick.
    let collapses_to_zero = |text: &str| {
        openrecorder_engine::parse_updown_decimal(text)
            .is_some_and(|v| v < 0.0 || (v > 0.0 && v < 1.0))
    };
    if [
        &cur.ms_text,
        &cur.hh_text,
        &cur.mm_text,
        &cur.ss_text,
        &cur.mss_text,
    ]
    .iter()
    .any(|text| collapses_to_zero(text))
    {
        return false;
    }
    match field {
        DelayField::Milliseconds => {
            let Some(ms) = parse_num(&cur.ms_text) else {
                return false;
            };
            let (hh, mm, ss, mss) = delay_hms_from_ms(ms);
            cur.ms_text = ms.clamp(0, DELAY_MS_MAX).to_string();
            cur.hh_text = hh.to_string();
            cur.mm_text = mm.to_string();
            cur.ss_text = ss.to_string();
            cur.mss_text = mss.to_string();
        }
        _ => {
            let (Some(hh), Some(mm), Some(ss), Some(mss)) = (
                parse_num(&cur.hh_text),
                parse_num(&cur.mm_text),
                parse_num(&cur.ss_text),
                parse_num(&cur.mss_text),
            ) else {
                return false;
            };
            let hh = hh.clamp(0, DELAY_HH_MAX);
            let mm = mm.clamp(0, DELAY_MM_MAX);
            let ss = ss.clamp(0, DELAY_SS_MAX);
            let mss = mss.clamp(0, DELAY_MSS_MAX);
            let ms = delay_ms_from_hms(hh, mm, ss, mss).clamp(0, DELAY_MS_MAX);
            cur.ms_text = ms.to_string();
            // Normalise the edited field's text to the clamped value
            // (the specified NumericUpDown would display the clamped number).
            match field {
                DelayField::Hours => cur.hh_text = hh.to_string(),
                DelayField::Minutes => cur.mm_text = mm.to_string(),
                DelayField::Seconds => cur.ss_text = ss.to_string(),
                DelayField::MillisecondsPart => cur.mss_text = mss.to_string(),
                DelayField::Milliseconds => unreachable!(),
            }
        }
    }
    true
}

/// Largest stored delay [`DelayDraft::load`] can show: the hour
/// component must fit `tbHH` (Maximum=100), so 100h59m59.999s.
const DELAY_EDITABLE_MS_MAX: i64 = 363_599_999;

/// Why the delay editor refuses a stored DELAY, for the message shown
/// when double-clicking the row would otherwise silently do nothing
/// (a hand-edited or recorded value outside the editor's ranges plays
/// back as stored but cannot be opened — see [`DelayDraft::load`]).
/// `None` for a non-DELAY command or an editable value.
fn delay_editor_refusal(cmd: &dyn MacroCommand) -> Option<String> {
    let EditDialogFields::Delay(f) = cmd.edit_dialog_fields()? else {
        return None;
    };
    let ms = f.pause_in_milliseconds as i64;
    let rand_ms = f.randomize_milliseconds as i64;
    let ms_out = !(0..=DELAY_EDITABLE_MS_MAX).contains(&ms);
    let rand_out = f.randomize && !(0..=DELAY_RAND_MAX).contains(&rand_ms);
    if !ms_out && !rand_out {
        return None;
    }
    let mut parts = Vec::new();
    if ms_out {
        parts.push(format!("the delay is {ms} milliseconds"));
    }
    if rand_out {
        parts.push(format!("the randomize amount is {rand_ms} milliseconds"));
    }
    // Bulk-edit can rewrite the base delay of a selected row but never
    // touches the randomize amount, so only offer it when it can
    // actually make the row editable again.
    let remedy = if rand_out {
        "To change it, edit the macro file."
    } else {
        "To change it, select the row and use \
         \"Bulk edit delays in the selection...\", or edit the macro file."
    };
    Some(format!(
        "This DELAY command can't be opened in the delay editor: {}, \
         outside the range the editor can show (delay 0 to \
         {DELAY_EDITABLE_MS_MAX} milliseconds, randomize 0 to \
         {DELAY_RAND_MAX} milliseconds). It plays back exactly as \
         stored. {remedy}",
        parts.join(" and ")
    ))
}

impl DelayDraft {
    /// `EditDelayForm_Load`: `tbMilliseconds.Value = PauseInMilliseconds`
    /// then `GetHHMMSSStringFromMilliseconds`. The stored randomize
    /// amount is shown (clamped) even while Randomize is unchecked:
    /// the loader keeps such an amount, and showing 0 made an
    /// untouched OK silently rewrite it to 0 — checking Randomize
    /// later then lost the stored value. While it stays unchecked
    /// and unedited, [`DelayDraft::apply`] preserves it verbatim.
    ///
    /// None of the specified `.Value` writes is wrapped in try/catch, so an
    /// out-of-range stored value throws out of `Form.Load` and the
    /// dialog fails to open. Mirrored by refusing the draft:
    /// `tbMilliseconds` (0..=1e9), `tbRandomizeMS` (0..=1e8, only when
    /// Randomize is checked), and `tbHH.Value = hours` where tbHH keeps
    /// the default Maximum=100 — i.e. `ms >= 363_600_000` (101h) throws.
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::Delay(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        let ms = f.pause_in_milliseconds as i64;
        if !(0..=DELAY_MS_MAX).contains(&ms) {
            return None;
        }
        if f.randomize && !(0..=DELAY_RAND_MAX).contains(&(f.randomize_milliseconds as i64)) {
            return None;
        }
        // `(int)tbMilliseconds.Value / 1000 / 3600` — C# int division.
        if (ms / 1000) / 3600 > DELAY_HH_MAX {
            return None;
        }
        let (hh, mm, ss, mss) = delay_hms_from_ms(ms);
        Some(Self {
            ms_text: (f.pause_in_milliseconds as i64)
                .clamp(0, DELAY_MS_MAX)
                .to_string(),
            hh_text: hh.to_string(),
            mm_text: mm.to_string(),
            ss_text: ss.to_string(),
            mss_text: mss.to_string(),
            randomize: f.randomize,
            randomize_ms_text: (f.randomize_milliseconds as i64)
                .clamp(0, DELAY_RAND_MAX)
                .to_string(),
        })
    }

    /// `SaveCommand` — only `tbMilliseconds.Value` is persisted; the
    /// HH/MM/SS/MSS fields are display-only (they were synced live). All
    /// five must still parse because the specified NumericUpDowns always hold
    /// valid numbers.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Delay(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let ms = parse_clamped_zero_is_value(&self.ms_text, DELAY_MS_MAX, "Milliseconds")?;
        // The milliseconds field (max 1e9) and HH=100/MM=60 can combine
        // into a total `load` then refuses (hour component > 100, i.e.
        // ms >= 363_600_000) — saving it would trap the row
        // un-editable. Reject here so the dialog stays open instead.
        if (ms / 1000) / 3600 > DELAY_HH_MAX {
            return Err(DialogReject::Message(
                "Delay cannot exceed 363599999 milliseconds (100 hours 59 minutes 59 seconds).",
            ));
        }
        // Hygiene: reject leftover unparseable text the poll couldn't
        // sync (impossible through the specified NumericUpDowns).
        for (text, max, field) in [
            (&self.hh_text, DELAY_HH_MAX, "Hours"),
            (&self.mm_text, DELAY_MM_MAX, "Minutes"),
            (&self.ss_text, DELAY_SS_MAX, "Seconds"),
            (&self.mss_text, DELAY_MSS_MAX, "Milliseconds part"),
        ] {
            parse_clamped_zero_is_value(text, max, field)?;
        }
        // The inactive randomize amount survives untouched: while
        // Randomize stays unchecked and the field still holds the
        // clamped display of the stored amount (which may itself
        // be out of range — load only refuses it when checked),
        // keep the stored value instead of rewriting it. Checking
        // Randomize opts into the displayed, in-range amount, so
        // saving can never trap the row un-editable. Audit E4:
        // tbRandomizeMS is disabled while unchecked, so leftover
        // unparseable text must not trap OK either — it falls back
        // to the stored amount. Enabled still rejects garbage.
        let stored_rand = prev.randomize_milliseconds as i64;
        let randomize_ms = if !self.randomize
            && self.randomize_ms_text == stored_rand.clamp(0, DELAY_RAND_MAX).to_string()
        {
            stored_rand
        } else {
            match parse_clamped_zero_is_value(
                &self.randomize_ms_text,
                DELAY_RAND_MAX,
                "Random milliseconds",
            ) {
                Ok(v) => v,
                Err(_) if !self.randomize => stored_rand,
                Err(e) => return Err(e),
            }
        };
        let fields = DelayDialogFields {
            pause_in_milliseconds: ms as i32,
            randomize: self.randomize,
            randomize_milliseconds: randomize_ms as i32,
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::Delay(fields));
        Ok(())
    }

    pub fn from_form(form: &EditDelayForm) -> Self {
        Self {
            ms_text: form.get_ms_text().to_string(),
            hh_text: form.get_hh_text().to_string(),
            mm_text: form.get_mm_text().to_string(),
            ss_text: form.get_ss_text().to_string(),
            mss_text: form.get_mss_text().to_string(),
            randomize: form.get_randomize(),
            randomize_ms_text: form.get_randomize_ms_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditDelayForm) {
        form.set_ms_text(self.ms_text.as_str().into());
        form.set_hh_text(self.hh_text.as_str().into());
        form.set_mm_text(self.mm_text.as_str().into());
        form.set_ss_text(self.ss_text.as_str().into());
        form.set_mss_text(self.mss_text.as_str().into());
        form.set_randomize(self.randomize);
        form.set_randomize_ms_text(self.randomize_ms_text.as_str().into());
    }
}

/// 50ms `poll` handler shared by the timer and the OK path: detect the
/// edited field, run the specified sync and write derived values back.
fn delay_poll_sync(form: &EditDelayForm, baseline: &Rc<RefCell<DelayDraft>>) {
    let mut cur = DelayDraft::from_form(form);
    let mut base = baseline.borrow_mut();
    if cur == *base {
        return;
    }
    if delay_resync(&mut cur, &base) {
        cur.apply_to_form(form);
    }
    *base = cur;
}

// ===========================================================================
// EditWaitForWindowForm / EditWaitProcessForm
// ===========================================================================

// ntxPause Maximum = 1000000, Minimum = 0 (0 = infinite).
const WAIT_TIMEOUT_MAX: i64 = 1_000_000;

/// Resolve a WAIT timeout field against the stored value. The
/// loader accepts timeouts past the field bound and playback
/// honours them, but load shows such a value clamped — while the
/// field still holds exactly that clamped text, OK keeps the
/// stored timeout instead of silently rewriting it to the bound
/// (an edit to any other field included). Edited text parses
/// and clamps, except that 0 is the deliberate wait-forever
/// value: a typed negative or a fraction in (0, 1) must reject
/// like garbage instead of clamping/truncating into an
/// unbounded wait. An explicit 0 still means wait forever, and
/// over-max still clamps.
fn resolve_wait_timeout(text: &str, stored: i64) -> Result<i64, DialogReject> {
    if !(0..=WAIT_TIMEOUT_MAX).contains(&stored)
        && text == stored.clamp(0, WAIT_TIMEOUT_MAX).to_string()
    {
        return Ok(stored);
    }
    openrecorder_engine::parse_updown_decimal(text)
        .filter(|v| *v == 0.0 || *v >= 1.0)
        .map(|v| v.trunc().clamp(0.0, WAIT_TIMEOUT_MAX as f64) as i64)
        .ok_or(DialogReject::InvalidNumber("Wait timeout"))
}

/// `ComboBox.Sorted = true` approximation — the desktop UI sorts with the
/// current culture's linguistic compare (case-insensitive primary);
/// we sort case-insensitively then ordinally for determinism.
fn sort_titles(mut items: Vec<String>) -> Vec<String> {
    items.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    items
}

/// `FillWindowsList` — sorted visible window titles for the combo.
pub fn window_titles_for_dialog(host: &dyn PlatformHost) -> Vec<String> {
    sort_titles(host.window_titles())
}

/// `FillProcList` — sorted process names for the combo. The the desktop UI
/// `EditWaitProcessForm` adds every `Process.GetProcesses()` entry —
/// duplicates remain (many `svchost`); `Sorted = true` sorts but does
/// NOT dedup. (The `Distinct().OrderBy` helper belongs to the Avalonia
/// reference, not the shipped the desktop UI form.)
pub fn process_names_for_dialog(host: &dyn PlatformHost) -> Vec<String> {
    sort_titles(host.process_names())
}

/// `EditWaitForWindowForm` field state (the title list itself is an
/// `in`-only prop refreshed via [`window_titles_for_dialog`]).
#[derive(Debug, Clone, PartialEq)]
pub struct WaitForWindowDraft {
    pub window_title_text: String,
    /// 0 = wait for appear (rbExists), 1 = disappear (rbNotExists).
    pub wait_index: i32,
    pub treat_as_regex: bool,
    pub timeout_text: String,
}

impl WaitForWindowDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::WaitForWindow(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            window_title_text: f.window_caption.clone(),
            wait_index: if f.exists { 0 } else { 1 },
            treat_as_regex: f.treat_as_regex,
            timeout_text: f
                .pause_in_milliseconds
                .clamp(0, WAIT_TIMEOUT_MAX)
                .to_string(),
        })
    }

    /// `SaveCommand`: blank title -> MessageBox +
    /// `PreventFormClose`; otherwise the text is saved verbatim.
    /// Blank is the engine playback guard's definition, not a
    /// plain trim: a caption of only collation-ignorable chars
    /// (soft hyphen, zero-width space — paste artefacts `Trim`
    /// does not remove) is invisible in the list and matches no
    /// real title, so saving it would store a wait playback
    /// errors on instead of running.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::WaitForWindow(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let caption = preserved_caption_field(
            &prev.window_caption,
            &self.window_title_text,
            prev.treat_as_regex,
            self.treat_as_regex,
        );
        if wait_window_caption_is_blank(&caption.normalized) {
            return Err(DialogReject::MessageFocused {
                text: "Enter a window title please",
                focus: "windows",
            });
        }
        let timeout = resolve_wait_timeout(&self.timeout_text, prev.pause_in_milliseconds)?;
        reject_caption_nul(&caption.stored, self.treat_as_regex)?;
        if caption.needs_representability_check() {
            reject_caption_line_break(&self.window_title_text)?;
            reject_caption_unrepresentable(
                &caption.stored,
                self.treat_as_regex,
                CaptionTail::Wait {
                    exists: self.wait_index == 0,
                    timeout_ms: timeout,
                },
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
        let fields = WaitForWindowDialogFields {
            window_caption: caption.stored,
            exists: self.wait_index == 0,
            pause_in_milliseconds: timeout,
            treat_as_regex: self.treat_as_regex,
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::WaitForWindow(fields));
        Ok(())
    }

    pub fn from_form(form: &EditWaitForWindowForm) -> Self {
        Self {
            window_title_text: form.get_window_title_text().to_string(),
            wait_index: form.get_wait_index(),
            treat_as_regex: form.get_treat_as_regex(),
            timeout_text: form.get_timeout_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditWaitForWindowForm) {
        form.set_window_title_text(self.window_title_text.as_str().into());
        form.set_wait_index(self.wait_index);
        form.set_treat_as_regex(self.treat_as_regex);
        form.set_timeout_text(self.timeout_text.as_str().into());
    }
}

/// `EditWaitProcessForm` field state.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitForProcessDraft {
    pub process_name_text: String,
    /// 0 = wait for appear (rbExists), 1 = disappear (rbNotExists).
    pub wait_index: i32,
    pub treat_as_regex: bool,
    pub timeout_text: String,
}

impl WaitForProcessDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::WaitForProcess(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            process_name_text: f.process_name.clone(),
            wait_index: if f.exists { 0 } else { 1 },
            treat_as_regex: f.treat_as_regex,
            timeout_text: f
                .pause_in_milliseconds
                .clamp(0, WAIT_TIMEOUT_MAX)
                .to_string(),
        })
    }

    /// `SaveCommand`: blank (after `Trim`) name -> MessageBox +
    /// `PreventFormClose`; otherwise the text is saved verbatim.
    /// A name that is only whitespace around the ".exe" suffix
    /// playback strips (".exe" alone) is blank too: it would
    /// match every running process, so saving it would store a
    /// wait that never waits for the named process.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::WaitForProcess(f)) => f,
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
                text: "Enter a process name please",
                focus: "processes",
            });
        }
        let timeout = resolve_wait_timeout(&self.timeout_text, prev.pause_in_milliseconds)?;
        reject_caption_nul(&name.stored, self.treat_as_regex)?;
        if name.needs_representability_check() {
            reject_process_name_line_break(&self.process_name_text)?;
            reject_caption_unrepresentable(
                &name.stored,
                self.treat_as_regex,
                CaptionTail::Wait {
                    exists: self.wait_index == 0,
                    timeout_ms: timeout,
                },
            )?;
        }
        reject_unmatchable_regex(
            &name.stored,
            self.treat_as_regex,
            &prev.process_name,
            prev.treat_as_regex,
            true,
            "processes",
        )?;
        let fields = WaitForProcessDialogFields {
            process_name: name.stored,
            exists: self.wait_index == 0,
            pause_in_milliseconds: timeout,
            treat_as_regex: self.treat_as_regex,
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::WaitForProcess(fields));
        Ok(())
    }

    pub fn from_form(form: &EditWaitProcessForm) -> Self {
        Self {
            process_name_text: form.get_process_name_text().to_string(),
            wait_index: form.get_wait_index(),
            treat_as_regex: form.get_treat_as_regex(),
            timeout_text: form.get_timeout_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditWaitProcessForm) {
        form.set_process_name_text(self.process_name_text.as_str().into());
        form.set_wait_index(self.wait_index);
        form.set_treat_as_regex(self.treat_as_regex);
        form.set_timeout_text(self.timeout_text.as_str().into());
    }
}

// ===========================================================================
// EditWaitForUserForm
// ===========================================================================

/// `EditWaitForUserForm` field state.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitForUserDraft {
    /// 0 = wait for ANY activity (rbWaitForAny), 1 = hotkey (rbWaitForHotkey).
    pub wait_index: i32,
    pub hotkey_vk: i32,
    /// `HotkeyModifiers` flags (Alt=1 Ctrl=2 Shift=4 Win=8).
    pub hotkey_mods: i32,
    pub timeout_text: String,
}

impl WaitForUserDraft {
    pub fn load(cmd: &dyn MacroCommand) -> Option<Self> {
        let EditDialogFields::WaitForUser(f) = cmd.edit_dialog_fields()? else {
            return None;
        };
        Some(Self {
            wait_index: if f.wait_for_anything { 0 } else { 1 },
            hotkey_vk: f.key,
            hotkey_mods: f.modifiers.0,
            timeout_text: f
                .pause_in_milliseconds
                .clamp(0, WAIT_TIMEOUT_MAX)
                .to_string(),
        })
    }

    /// `SaveCommand` without a known abort-playback chord (tests /
    /// callers with no settings at hand): no resume-vs-abort check.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        self.apply_with_abort_chord(cmd, 0, HotkeyModifiers::NONE)
    }

    /// `SaveCommand`: timeout and `WaitForAnything` always write;
    /// `Key`/`Modifiers` only in hotkey mode (the engine accessor repeats
    /// the guard). Hotkey mode with an unarmable chord rejects: the
    /// empty chord (Backspace/Delete in the capture control clears it
    /// to vk 0) and a stored Win-key/past-byte-range VK alike — the
    /// capture control shows those as "None", playback arms only
    /// `is_armable_hotkey_vk` chords and silently skips the wait
    /// entirely for the rest, so saving one would store a command
    /// that does nothing while looking armed. A stored command that
    /// already carries such a chord in hotkey mode stays saveable,
    /// though: an unrelated edit (the timeout) must not wedge on a
    /// value the user never touched.
    /// A resume chord equal to the abort-playback chord also rejects
    /// when the user changed it onto that chord or switched a stored
    /// abort chord into hotkey mode: playback registers resume first,
    /// so the press would resume instead of aborting and the abort
    /// hotkey would be dead for the whole wait. A stored command that
    /// already carries the conflicting chord in hotkey mode stays
    /// saveable (unrelated edits must not wedge the dialog).
    pub fn apply_with_abort_chord(
        &self,
        cmd: &mut dyn MacroCommand,
        abort_vk: i32,
        abort_mods: HotkeyModifiers,
    ) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::WaitForUser(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        if self.wait_index != 0
            && !is_armable_hotkey_vk(self.hotkey_vk)
            && (prev.wait_for_anything || prev.key != self.hotkey_vk)
        {
            return Err(DialogReject::Message("Enter a hotkey please"));
        }
        // Effective chords, like playback's own conflict check:
        // canonical modifiers (Win included, so a Win resume chord
        // next to a plain abort chord is a different chord, and
        // stray stored bits do not disguise an identical one) and
        // canonical VK spellings (Print vs Snapshot, generic vs
        // left-hand modifiers grab the same physical key, so an
        // alias resume chord kills abort exactly like the exact
        // spelling). The unchanged exemption is effective too:
        // respelling a stored conflicting chord to its alias (or
        // to the abort spelling) arms the same chord the stored
        // command already carried, so it must not wedge the edit.
        if self.wait_index != 0
            && hotkey_chords_collide(
                self.hotkey_vk,
                HotkeyModifiers(self.hotkey_mods),
                abort_vk,
                abort_mods,
            )
            && (prev.wait_for_anything
                || canonical_hotkey_vk(prev.key) != canonical_hotkey_vk(self.hotkey_vk)
                || prev.modifiers.canonical() != HotkeyModifiers(self.hotkey_mods).canonical())
        {
            return Err(DialogReject::Message(
                "That hotkey is already assigned to 'Abort playback' — \
                 pressing it during the wait would resume instead of \
                 aborting. Choose a different hotkey, or change \
                 'Abort playback' in Settings.",
            ));
        }
        let timeout = resolve_wait_timeout(&self.timeout_text, prev.pause_in_milliseconds)?;
        // Stray modifier bits outside Alt/Ctrl/Shift/Win round-trip
        // in the file (playback arms only the canonical mask), but
        // the capture control drops them on load — while the chord
        // is otherwise untouched, keep the stored modifiers instead
        // of silently rewriting them to the canonical form. A
        // captured modifier change differs from the canonical
        // stored value and wins as before.
        let modifiers = if self.hotkey_vk == prev.key
            && HotkeyModifiers(self.hotkey_mods) == prev.modifiers.canonical()
        {
            prev.modifiers
        } else {
            HotkeyModifiers(self.hotkey_mods)
        };
        let fields = WaitForUserDialogFields {
            wait_for_anything: self.wait_index == 0,
            key: self.hotkey_vk,
            modifiers,
            pause_in_milliseconds: timeout,
        };
        cmd.apply_edit_dialog_fields(&EditDialogFields::WaitForUser(fields));
        Ok(())
    }

    pub fn from_form(form: &EditWaitForUserForm) -> Self {
        Self {
            wait_index: form.get_wait_index(),
            hotkey_vk: form.get_hotkey_vk(),
            hotkey_mods: form.get_hotkey_mods(),
            timeout_text: form.get_timeout_text().to_string(),
        }
    }

    pub fn apply_to_form(&self, form: &EditWaitForUserForm) {
        form.set_wait_index(self.wait_index);
        form.set_hotkey_vk(self.hotkey_vk);
        form.set_hotkey_mods(self.hotkey_mods);
        form.set_timeout_text(self.timeout_text.as_str().into());
    }
}

// ===========================================================================
// open_edit_* — instantiate + wire + show lifecycle
// ===========================================================================
//
// Each returns `Ok(())` once the window is shown; completion is reported
// through `on_closed` exactly once. A command that isn't the matching
// editable type reports `Cancelled` immediately without showing.

// `focus-field` forwarders for the two batch-1 dialogs whose C#
// `SaveCommand` calls `Control.Focus()` (WAIT FOR WINDOW / WAIT FOR
// PROCESS); the other four have no `.Focus()` site.
impl_focus_field!(EditWaitForWindowForm, EditWaitProcessForm);

/// Instantiate, populate and show `EditMouseForm`. Requires the platform
/// host for the cursor readout, F2 capture and F3 hide-recorder.
pub fn open_edit_mouse(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match MouseDraft::load(&*cmd.lock().unwrap_or_else(|e| e.into_inner())) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditMouseForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
    }));

    {
        let weak = form.as_weak();
        let host = host.clone();
        form.on_poll(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    // `hide()` keeps the component (and its Slint poll
                    // timer) alive — disarm the timer once the window
                    // is gone so a closed dialog can't poll forever.
                    if !f.window().is_visible() {
                        f.set_poll_active(false);
                        return;
                    }
                    mouse_poll_cursor(&f, &*host);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        let host = host.clone();
        form.on_capture_position(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    let mut d = MouseDraft::from_form(&f);
                    mouse_capture_position(&mut d, &*host);
                    d.apply_to_form(&f);
                }
            })
        });
    }
    {
        let session = session.clone();
        let hide = hooks.hide_recorder.clone();
        form.on_hide_recorder(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(h) = &hide {
                    h();
                }
            })
        });
    }
    {
        let session = session.clone();
        let notify = hooks.notify.clone();
        form.on_field_help(move |key: SharedString| {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(n) = &notify {
                    n(NotifyRequest::titled(mouse_help_text(key.as_str()), "Help"));
                }
            })
        });
    }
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
                let draft = MouseDraft::from_form(&f);
                let mut guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
                match draft.apply(&mut *guard) {
                    Ok(()) => finish_dialog(&weak, &session, DialogOutcome::Confirmed),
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
                if let Some(_f) = weak.upgrade() {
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
    // `EditMouseForm_Load`: `ActiveControl = cmbEventType`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditKeyboardForm`.
pub fn open_edit_keyboard(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = {
        let guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
        match KeyboardDraft::load(&*guard) {
            Some(d) => d,
            None => {
                // A stored key code outside the editor's range refuses
                // to open — say why instead of silently doing nothing,
                // so the row doesn't look broken. A non-KEYBOARD
                // command routed here by mistake stays a silent cancel.
                if let Some(message) = keyboard_editor_refusal(&*guard) {
                    if let Some(notify) = &hooks.notify {
                        notify(NotifyRequest::error(message));
                    }
                }
                drop(guard);
                on_closed(DialogOutcome::Cancelled);
                return Ok(());
            }
        }
    };
    let form = EditKeyboardForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
    }));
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
                let draft = KeyboardDraft::from_form(&f);
                let mut guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
                match draft.apply(&mut *guard) {
                    Ok(()) => finish_dialog(&weak, &session, DialogOutcome::Confirmed),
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
    // `EditKeyboardForm_Load`: `ActiveControl = cmbEventType`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditDelayForm`. A 50ms `poll` keeps
/// the HH/MM/SS/MSS fields in sync like the specified `ValueChanged`/`KeyUp`
/// handlers.
pub fn open_edit_delay(
    cmd: SharedCommand,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = {
        let guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
        match DelayDraft::load(&*guard) {
            Some(d) => d,
            None => {
                // A stored DELAY outside the editor's ranges (negative,
                // over 100 hours, randomize over its maximum) refuses
                // to open — say why instead of silently doing nothing,
                // so the row doesn't look broken. A non-DELAY command
                // routed here by mistake stays a silent cancel.
                if let Some(message) = delay_editor_refusal(&*guard) {
                    if let Some(notify) = &hooks.notify {
                        notify(NotifyRequest::error(message));
                    }
                }
                drop(guard);
                on_closed(DialogOutcome::Cancelled);
                return Ok(());
            }
        }
    };
    let form = EditDelayForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
    }));
    let baseline = Rc::new(RefCell::new(draft));
    {
        let weak = form.as_weak();
        let baseline = baseline.clone();
        form.on_poll(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    // Same lifetime gate as the mouse form's poll —
                    // disarm the timer once the window is hidden.
                    if !f.window().is_visible() {
                        f.set_poll_active(false);
                        return;
                    }
                    delay_poll_sync(&f, &baseline);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let baseline = baseline.clone();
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
                // Final sync so an edit inside the last poll interval isn't lost.
                delay_poll_sync(&f, &baseline);
                let draft = DelayDraft::from_form(&f);
                let mut guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
                match draft.apply(&mut *guard) {
                    Ok(()) => finish_dialog(&weak, &session, DialogOutcome::Confirmed),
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
    // `EditDelayForm_Load`: `ActiveControl = tbMilliseconds`.
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditWaitForWindowForm`. `host`
/// supplies the (sorted) window-title list and the refresh button.
pub fn open_edit_wait_for_window(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match WaitForWindowDraft::load(&*cmd.lock().unwrap_or_else(|e| e.into_inner())) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditWaitForWindowForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let titles = window_titles_for_dialog(&*host);
    // `cmbWindows.Text = caption` selects the matching item — mirror
    // `SelectedIndex` so the dropdown highlights it on open, exact-only
    // in regex mode (see `window_combo_index_for_text`).
    let idx =
        window_combo_index_for_text(&titles, &draft.window_title_text, draft.treat_as_regex);
    form.set_window_titles(string_model(titles));
    form.set_window_title_index(idx);
    let session = Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
    }));
    {
        let weak = form.as_weak();
        let session = session.clone();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    // C# FillWindowsList clears items but keeps cmbWindows.Text.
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
                let draft = WaitForWindowDraft::from_form(&f);
                let mut guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
                match draft.apply(&mut *guard) {
                    Ok(()) => finish_dialog(&weak, &session, DialogOutcome::Confirmed),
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
    // `EditWaitForWindowForm_Load` sets no ActiveControl — the desktop UI
    // focuses btnOk (first tab stop / AcceptButton).
    form.invoke_focus_primary();
    Ok(())
}

/// Instantiate, populate and show `EditWaitForUserForm`.
/// `abort_vk`/`abort_mods` are the live Settings abort-playback
/// chord, checked against the resume chord on OK (see
/// [`WaitForUserDraft::apply_with_abort_chord`]).
pub fn open_edit_wait_for_user(
    cmd: SharedCommand,
    abort_vk: i32,
    abort_mods: HotkeyModifiers,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match WaitForUserDraft::load(&*cmd.lock().unwrap_or_else(|e| e.into_inner())) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditWaitForUserForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
    }));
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
                let draft = WaitForUserDraft::from_form(&f);
                let mut guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
                match draft.apply_with_abort_chord(&mut *guard, abort_vk, abort_mods) {
                    Ok(()) => finish_dialog(&weak, &session, DialogOutcome::Confirmed),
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

/// Instantiate, populate and show `EditWaitProcessForm`. `host`
/// supplies the (sorted) process-name list and the refresh button.
pub fn open_edit_wait_process(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match WaitForProcessDraft::load(&*cmd.lock().unwrap_or_else(|e| e.into_inner())) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled);
            return Ok(());
        }
    };
    let form = EditWaitProcessForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let names = process_names_for_dialog(&*host);
    // `ComboBox.Text` -> `SelectedIndex` mirror, exact-only in
    // regex mode (see `process_combo_index_for_text`).
    let idx =
        process_combo_index_for_text(&names, &draft.process_name_text, draft.treat_as_regex);
    form.set_process_names(string_model(names));
    form.set_process_name_index(idx);
    let session = Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
    }));
    {
        let weak = form.as_weak();
        let session = session.clone();
        let host = host.clone();
        let loaded_treat_as_regex = draft.treat_as_regex;
        form.on_refresh_list(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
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
                let draft = WaitForProcessDraft::from_form(&f);
                let mut guard = cmd.lock().unwrap_or_else(|e| e.into_inner());
                match draft.apply(&mut *guard) {
                    Ok(()) => finish_dialog(&weak, &session, DialogOutcome::Confirmed),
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
    // `EditWaitProcessForm_Load`: `ActiveControl = cmbProcesses`.
    form.invoke_focus_primary();
    Ok(())
}

// ===========================================================================
// Tests — pure draft/load/apply/validation coverage (no Slint loop needed)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::commands::input::{DelayCommand, KeyboardCommand, MouseCommand};
    use openrecorder_engine::commands_wait::{
        WaitForProcessCommand, WaitForUserCommand, WaitForWindowCommand,
    };
    use openrecorder_engine::HeadlessHost;

    // ----- Mouse -----

    #[test]
    fn mouse_load_roundtrip_absolute() {
        let cmd = MouseCommand {
            mouse_x: 100,
            mouse_y: -50,
            mouse_event_code: MouseEventCodes::Wheel,
            wheel_delta: 3,
            use_current_position_ignore_xy: false,
            coordinates_mode: CoordinatesMode::Absolute,
            randomize_coordinates_by: 5,
        };
        let draft = MouseDraft::load(&cmd).unwrap();
        assert_eq!(draft.event_text, "Wheel");
        assert_eq!(draft.event_index, 9);
        assert_eq!(draft.x_text, "100");
        assert_eq!(draft.y_text, "-50");
        assert_eq!(draft.coords_mode, 0);
        assert!(!draft.use_current_coords);
        assert_eq!(draft.randomize_text, "5");
    }

    #[test]
    fn mouse_apply_wheel_delta_for_wheel_events() {
        // "Wheel" persists the delta.
        let mut cmd = MouseCommand {
            wheel_delta: 7,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.event_text = "Wheel".to_string();
        draft.wheel_delta_text = "4".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.wheel_delta, 4);

        // "HorizontalWheel" enables the box and saves the delta.
        let mut cmd = MouseCommand {
            wheel_delta: 7,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.event_text = "HorizontalWheel".to_string();
        draft.wheel_delta_text = "4".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.wheel_delta, 4);
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::HorizontalWheel);
    }

    #[test]
    fn mouse_apply_wheel_delta_for_equivalent_wheel_event_forms() {
        // The editable combo accepts forms that resolve to Wheel
        // other than the exact text "Wheel" (surrounding spaces,
        // lowercase, the numeric discriminant); the delta box must
        // still save for those instead of silently keeping the old
        // delta.
        for event_text in [" Wheel ", "wheel", "522"] {
            let mut cmd = MouseCommand {
                wheel_delta: 7,
                ..Default::default()
            };
            let mut draft = MouseDraft::load(&cmd).unwrap();
            draft.event_text = event_text.to_string();
            draft.wheel_delta_text = "4".to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.mouse_event_code, MouseEventCodes::Wheel);
            assert_eq!(cmd.wheel_delta, 4, "event_text={event_text:?}");
        }
    }

    #[test]
    fn mouse_wheel_zero_delta_rejects_instead_of_saving_a_no_op() {
        // A Wheel/HorizontalWheel delta of 0 injects a zero scroll
        // at playback — the whole command does nothing, like the
        // INCREMENT CLIPBOARD 0 and MOVE WINDOW zero size the other
        // dialogs already refuse. Switching to a wheel event with
        // the fresh-insert delta still at 0, typing 0, and typing
        // a sub-1 fraction that truncates to 0 must all reject and
        // leave the command untouched.
        for (event_text, delta_text) in [
            ("Wheel", "0"),
            ("HorizontalWheel", "0"),
            ("Wheel", "0.5"),
            ("Wheel", "-0.5"),
        ] {
            let mut cmd = MouseCommand {
                wheel_delta: 7,
                ..Default::default()
            };
            let mut draft = MouseDraft::load(&cmd).unwrap();
            draft.event_text = event_text.to_string();
            draft.wheel_delta_text = delta_text.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::Message("Enter a valid wheel delta please")),
                "event_text={event_text:?} delta_text={delta_text:?}"
            );
            assert_eq!(cmd.wheel_delta, 7);
        }

        // Switching a non-wheel command to Wheel while its stored
        // delta is still the 0 default rejects too: the amount was
        // never chosen for a wheel event.
        let mut cmd = MouseCommand::default();
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.event_text = "Wheel".to_string();
        assert_eq!(
            draft.apply(&mut cmd),
            Err(DialogReject::Message("Enter a valid wheel delta please"))
        );

        // A stored wheel command already carrying delta 0 stays
        // saveable untouched (or with a sibling edit), like a
        // stored INCREMENT CLIPBOARD 0: rejecting it would trap
        // the dialog on a value the user never touched.
        let mut cmd = MouseCommand {
            mouse_event_code: MouseEventCodes::Wheel,
            wheel_delta: 0,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.x_text = "42".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 42);
        assert_eq!(cmd.wheel_delta, 0);
    }

    #[test]
    fn mouse_apply_clamps_and_rejects() {
        let mut cmd = MouseCommand::default();
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.x_text = "999999".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 100_000);

        draft.x_text = "abc".to_string();
        assert_eq!(draft.apply(&mut cmd), Err(DialogReject::InvalidNumber("X")));
    }

    #[test]
    fn updown_decimal_overflow_rejects_instead_of_clamping_to_max() {
        // Grammar/overflow pins live with the shared parser in the
        // engine (`updown_decimal_grammar_and_overflow`); here only
        // the dialog-level effect: overflow text rejects and keeps
        // the dialog open instead of clamping to the field Maximum
        // (typing 400 digits set X=10000 before that fix).
        let mut cmd = MouseCommand::default();
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.x_text = "9".repeat(400);
        assert_eq!(draft.apply(&mut cmd), Err(DialogReject::InvalidNumber("X")));
    }

    #[test]
    fn updown_negative_zero_and_long_mantissa_edges() {
        // "-0" truncates/clamps to plain 0 — no field can store a
        // negative zero, and "-0.5" truncates toward zero, not
        // down to -1. (Signed-zero/overflow grammar pins live with
        // the shared parser in the engine.)
        for text in ["-0", "0-", "-0.0", "-0.000"] {
            assert_eq!(parse_clamped(text, -100, 100, "X"), Ok(0));
        }
        assert_eq!(parse_clamped("-0.5", -100, 100, "X"), Ok(0));
        assert_eq!(parse_clamped("-1.5", -100, 100, "X"), Ok(-1));

        // Mantissas far past 50 digits: no panic, no overflow by
        // length alone, and the truncated field value is exact.
        assert_eq!(parse_clamped(&"0".repeat(200), -100, 100, "X"), Ok(0));
        assert_eq!(
            parse_clamped(&format!("-{}", "0".repeat(200)), -100, 100, "X"),
            Ok(0)
        );
        assert_eq!(
            parse_clamped(&format!("123.{}", "0".repeat(200)), -1000, 1000, "X"),
            Ok(123)
        );
        assert_eq!(
            parse_clamped(&format!("0.{}1", "0".repeat(200)), -100, 100, "X"),
            Ok(0)
        );
        assert_eq!(
            parse_clamped(&format!("-0.{}1", "0".repeat(200)), -100, 100, "X"),
            Ok(0)
        );
    }

    #[test]
    fn mouse_capture_position_preserves_far_monitor() {
        struct PosHost;
        impl PlatformHost for PosHost {
            fn get_cursor_pos(&self) -> Option<(i32, i32)> {
                Some((20_000, -20_000))
            }
        }
        let mut draft = MouseDraft::load(&MouseCommand::default()).unwrap();
        mouse_capture_position(&mut draft, &PosHost);
        // Past the old ±10000 designer bound: a cursor captured on a
        // far monitor must land in the fields verbatim, not clamped
        // to a point on a different display.
        assert_eq!(draft.x_text, "20000");
        assert_eq!(draft.y_text, "-20000");
    }

    #[test]
    fn mouse_far_monitor_coordinates_round_trip() {
        // Stored coordinates past ±10000 (recorded on a multi-monitor
        // desktop) survive load -> no-op OK -> save line -> reload
        // instead of being silently clamped on open.
        let mut cmd = MouseCommand {
            mouse_x: 20_000,
            mouse_y: -20_000,
            ..Default::default()
        };
        let draft = MouseDraft::load(&cmd).unwrap();
        assert_eq!(draft.x_text, "20000");
        assert_eq!(draft.y_text, "-20000");
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 20_000);
        assert_eq!(cmd.mouse_y, -20_000);
        let line = cmd.to_line();
        assert!(line.contains("20000"), "{line}");
        assert!(line.contains("-20000"), "{line}");
        let reloaded = MouseDraft::load(&cmd).unwrap();
        assert_eq!(reloaded.x_text, "20000");
        assert_eq!(reloaded.y_text, "-20000");

        // Typed boundary values: surrounding space, a leading `+` and
        // leading zeros parse to the number shown; the widened bound
        // itself is accepted and one past it clamps to the bound.
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.x_text = "  +0011520 ".to_string();
        draft.y_text = "-100000".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 11_520);
        assert_eq!(cmd.mouse_y, -100_000);
        draft.x_text = "100001".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 100_000);
    }

    // ----- Keyboard -----

    #[test]
    fn keyboard_load_named_and_keycode() {
        let mut cmd = KeyboardCommand {
            key_code: 65, // 'A'
            key_event_type: KeyboardEventType::KeyDown,
        };
        let draft = KeyboardDraft::load(&cmd).unwrap();
        assert_eq!(draft.key_text, "A");
        assert!(draft.key_index > 0);
        assert_eq!(draft.event_text, "KeyDown");

        // VK 200 has no name -> "KeyCode200" -> index 0 + raw code.
        cmd.key_code = 200;
        let draft = KeyboardDraft::load(&cmd).unwrap();
        assert_eq!(draft.key_index, 0);
        assert_eq!(draft.key_text, "key by keycode...");
        assert_eq!(draft.keycode_text, "200");
    }

    #[test]
    fn keyboard_apply_keycode_entry_wins() {
        let mut cmd = KeyboardCommand::default();
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        // Index 0 wins even though key_text still shows a name.
        draft.key_index = 0;
        draft.keycode_text = "200".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key_code, 200);

        // Named key path.
        draft.key_index = 30; // arbitrary non-zero
        draft.key_text = "B".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key_code, 66);
    }

    #[test]
    fn keyboard_keycode_negative_or_fraction_rejects_instead_of_unbound() {
        // Key code 0 is the deliberate unbound ("none") value, so a
        // typed negative (clamped to 0) or a fraction in (0, 1)
        // (truncated to 0) in the keycode field must reject like
        // garbage instead of silently storing an unbound key — the
        // combo-text spelling "KeyCode-5" already rejects. An
        // explicit 0 still means unbound, a fraction at or above 1
        // still truncates, and over-max still clamps.
        for bad in ["-5", "-1", "0.5", "-0.5", ""] {
            let mut cmd = KeyboardCommand {
                key_code: 65,
                ..Default::default()
            };
            let mut draft = KeyboardDraft::load(&cmd).unwrap();
            draft.key_index = 0;
            draft.keycode_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Key code")),
                "keycode {bad:?} must reject"
            );
            assert_eq!(cmd.key_code, 65, "rejected keycode {bad:?} mutated cmd");
        }
        let mut cmd = KeyboardCommand {
            key_code: 65,
            ..Default::default()
        };
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        draft.key_index = 0;
        draft.keycode_text = "0".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key_code, 0);
        draft.keycode_text = "65.9".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key_code, 65);
        draft.keycode_text = "99999".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key_code, 1000);
    }

    #[test]
    fn keyboard_apply_unknown_name_rejects() {
        let mut cmd = KeyboardCommand {
            key_code: 65,
            ..Default::default()
        };
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        draft.key_index = -1;
        draft.key_text = "not-a-key".to_string();
        assert!(draft.apply(&mut cmd).is_err());
        assert_eq!(cmd.key_code, 65);
    }

    #[test]
    fn keyboard_apply_trims_combo_whitespace() {
        // Validation trims event_text, so " KeyDown " was accepted but
        // stored as KeyUp (from_event_name saw the untrimmed text);
        // key_text with padding was rejected outright. Both combos
        // must behave like the mouse combo (" Wheel " accepted).
        let mut cmd = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyUp,
        };
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        draft.key_index = -1;
        draft.key_text = " B ".to_string();
        draft.event_text = " KeyDown ".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key_code, 66);
        assert_eq!(cmd.key_event_type, KeyboardEventType::KeyDown);
    }

    #[test]
    fn keyboard_apply_accepts_event_name_case_variants_engine_loads() {
        // The engine's event-name lookup is ASCII case-insensitive
        // (a hand-authored `Keyboard : A : keydown` line loads as
        // KeyDown and re-saves canonically), and key names in this
        // same dialog already accept any case ("enter", "f5") — so
        // typing the event in another case must not reject while
        // the identical spelling loads from disk. Unknown names
        // still reject instead of falling back to KeyUp.
        for (spelling, expected) in [
            ("keyup", KeyboardEventType::KeyUp),
            ("KEYDOWN", KeyboardEventType::KeyDown),
            ("Keypress", KeyboardEventType::KeyPress),
            ("systemkeydown", KeyboardEventType::KeyDown),
            (" SystemKeyDOWN ", KeyboardEventType::KeyDown),
        ] {
            let mut cmd = KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyPress,
            };
            let mut draft = KeyboardDraft::load(&cmd).unwrap();
            draft.event_text = spelling.to_string();
            draft
                .apply(&mut cmd)
                .unwrap_or_else(|_| panic!("event {spelling:?} rejected"));
            assert_eq!(cmd.key_event_type, expected, "{spelling:?}");
        }
        let mut cmd = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyDown,
        };
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        draft.event_text = "keydowm".to_string();
        assert_eq!(
            draft.apply(&mut cmd),
            Err(DialogReject::Message("Enter a valid key event please"))
        );
        assert_eq!(cmd.key_event_type, KeyboardEventType::KeyDown);
    }

    #[test]
    fn keyboard_apply_accepts_displayed_and_common_aliases() {
        // Menu labels (`PgUp`/`PgDn`/`Ins`/`Del`), hotkey-capture
        // names (`Backspace`/`CapsLock`/`ScrollLock`) and common
        // spellings (`Esc`, `Spacebar`, bare modifiers) load from
        // `.mcr` Keyboard lines, so typing the same name into the
        // dialog must not be rejected as an invalid key. The stored
        // code is the intended VK and reopening the dialog shows
        // the canonical spelling, unchanged.
        for (name, vk, canonical) in [
            ("PgUp", 33, "PageUP"),
            ("PgDn", 34, "PageDOWN"),
            ("Ins", 45, "Insert"),
            ("Del", 46, "Delete"),
            ("Backspace", 8, "Back"),
            ("CapsLock", 20, "Capital"),
            ("ScrollLock", 145, "Scroll"),
            ("Esc", 27, "Escape"),
            ("Spacebar", 32, "Space"),
            ("Shift", 16, "key by keycode..."),
            ("Control", 17, "key by keycode..."),
            ("Ctrl", 17, "key by keycode..."),
            ("Alt", 18, "Menu"),
        ] {
            let mut cmd = KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyPress,
            };
            let mut draft = KeyboardDraft::load(&cmd).unwrap();
            draft.key_index = -1;
            draft.key_text = name.to_string();
            draft
                .apply(&mut cmd)
                .unwrap_or_else(|_| panic!("alias {name} rejected"));
            assert_eq!(cmd.key_code, vk, "{name}");
            let reopened = KeyboardDraft::load(&cmd).unwrap();
            assert_eq!(reopened.key_text, canonical, "display for {name}");
        }
    }

    #[test]
    fn keyboard_apply_invisible_char_spellings_match_lookup() {
        // Same recognition as `--abortkey`/`--pausekey` and the
        // `.mcr` path: a collation-ignorable inside the name (or
        // the `KeyCode` prefix) is invalid for the zero tail just
        // as for any other code, NBSP padding is trimmed like
        // other whitespace, and the Kelvin-sign prefix the lookup
        // accepts for `KeyCode5` is accepted for `KeyCode0`.
        let mut cmd = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyDown,
        };
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        draft.key_index = -1;
        for bad in [
            "Key\u{AD}Code0",
            "Key\u{200B}Code0",
            "\u{AD}KeyCode0",
            "KeyCode\u{AD}0",
            "KeyCode0\u{AD}",
            "no\u{AD}ne",
            "Ent\u{AD}er",
            "Key\u{A0}Code0",
        ] {
            draft.key_text = bad.to_string();
            assert!(draft.apply(&mut cmd).is_err(), "key {bad:?}");
            assert_eq!(cmd.key_code, 65, "rejected key {bad:?} mutated cmd");
        }
        for good in [
            "\u{212A}eyCode0",
            "\u{A0}KeyCode0\u{A0}",
            "\u{A0}none\u{A0}",
        ] {
            cmd.key_code = 65;
            draft.key_text = good.to_string();
            draft
                .apply(&mut cmd)
                .unwrap_or_else(|_| panic!("key {good:?} rejected"));
            assert_eq!(cmd.key_code, 0, "key {good:?}");
        }
    }

    #[test]
    fn keyboard_apply_unbound_name_any_case() {
        // VK 0 loads as "none" here but the hotkey surfaces show
        // "None", `--abortkey`/`--pausekey` accept any case, and
        // every other key name in this combo matches
        // case-insensitively ("enter", "f5") — typing "None" used
        // to be rejected as an invalid key instead of unbinding.
        for name in ["none", "None", "NONE", "nOnE", " None ", "\u{A0}NONE\u{A0}"] {
            let mut cmd = KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyPress,
            };
            let mut draft = KeyboardDraft::load(&cmd).unwrap();
            draft.key_index = -1;
            draft.key_text = name.to_string();
            draft
                .apply(&mut cmd)
                .unwrap_or_else(|_| panic!("unbound spelling {name:?} rejected"));
            assert_eq!(cmd.key_code, 0, "{name:?}");
            // Reopening shows the canonical load display.
            assert_eq!(KeyboardDraft::load(&cmd).unwrap().key_text, "none");
        }
        // Near-misses stay invalid and do not mutate the command.
        let mut cmd = KeyboardCommand {
            key_code: 65,
            ..Default::default()
        };
        let mut draft = KeyboardDraft::load(&cmd).unwrap();
        draft.key_index = -1;
        for bad in ["non", "nonee", "no\u{AD}ne"] {
            draft.key_text = bad.to_string();
            assert!(draft.apply(&mut cmd).is_err(), "key {bad:?}");
            assert_eq!(cmd.key_code, 65, "rejected key {bad:?} mutated cmd");
        }
    }

    #[test]
    fn mouse_keyboard_apply_reject_unknown_combo_text() {
        // Editable combos: a typo must not silently store a different
        // action (mouse LeftButtonDown / keyboard vk 0 / KeyUp).
        let mut cmd = MouseCommand::default();
        let mut draft = MouseDraft::load(&cmd).unwrap();
        for bad in ["Clik", "", "  ", "Click, Bogus"] {
            draft.event_text = bad.to_string();
            assert!(draft.apply(&mut cmd).is_err(), "mouse event {bad:?}");
        }
        draft.event_text = "LeftButtonDown".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_event_code, MouseEventCodes::LeftButtonDown);

        let mut kcmd = KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyDown,
        };
        let mut kdraft = KeyboardDraft::load(&kcmd).unwrap();
        kdraft.key_index = -1;
        for bad in ["not-a-key", "", "KeyCode-5", "KeyCode99999"] {
            kdraft.key_text = bad.to_string();
            assert!(kdraft.apply(&mut kcmd).is_err(), "key {bad:?}");
            assert_eq!(kcmd.key_code, 65, "rejected key {bad:?} mutated cmd");
        }
        kdraft.key_text = "B".to_string();
        kdraft.event_text = "KeyPresss".to_string();
        assert!(kdraft.apply(&mut kcmd).is_err());
        assert_eq!(kcmd.key_code, 65);
    }

    #[test]
    fn mouse_apply_ignores_garbage_xy_when_use_current_coords() {
        // Audit E4: X/Y disabled under "ignore coordinates" — garbage
        // leftover text keeps stored coords instead of trapping OK;
        // the same garbage with the fields enabled still rejects.
        let mut cmd = MouseCommand {
            mouse_x: 100,
            mouse_y: -50,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.x_text = "abc".to_string();
        draft.y_text = "".to_string();
        draft.use_current_coords = true;
        draft.apply(&mut cmd).unwrap();
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (100, -50));
        assert!(cmd.use_current_position_ignore_xy);

        draft.use_current_coords = false;
        assert!(matches!(
            draft.apply(&mut cmd),
            Err(DialogReject::InvalidNumber(_))
        ));
    }

    #[test]
    fn mouse_out_of_bound_stored_coords_survive_untouched_ok() {
        // A stored coordinate past the ±100000 field bound loads
        // clamped for display; an untouched OK must not rewrite it
        // to the bound — least of all under "ignore coordinates",
        // where X/Y are disabled and the displayed clamp cannot be
        // corrected. Edited text still parses and clamps as before.
        for use_current in [false, true] {
            let mut cmd = MouseCommand {
                mouse_x: 200_000,
                mouse_y: -200_000,
                use_current_position_ignore_xy: use_current,
                ..Default::default()
            };
            let draft = MouseDraft::load(&cmd).unwrap();
            assert_eq!(draft.x_text, "100000");
            assert_eq!(draft.y_text, "-100000");
            draft.apply(&mut cmd).unwrap();
            assert_eq!(
                (cmd.mouse_x, cmd.mouse_y),
                (200_000, -200_000),
                "use_current={use_current}"
            );
            assert!(cmd.to_line().contains("200000"), "{}", cmd.to_line());
        }

        // Editing either field opts back into parse-and-clamp: a
        // typed in-bound value saves verbatim, a typed out-of-bound
        // value clamps to the bound, and the untouched axis keeps
        // its stored coordinate.
        let mut cmd = MouseCommand {
            mouse_x: 200_000,
            mouse_y: -200_000,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.x_text = "50000".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!((cmd.mouse_x, cmd.mouse_y), (50_000, -200_000));
        draft.x_text = "100001".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 100_000);
    }

    #[test]
    fn mouse_out_of_range_wheel_and_randomize_survive_untouched_ok() {
        // The loader accepts the full i32 range for wheel delta and
        // randomize, and playback uses both verbatim, but the dialog
        // fields only span ±1000 / 0..=100 and load clamped for
        // display. An untouched OK (or editing a sibling field)
        // must not silently rewrite the stored values to the field
        // bounds; editing the field itself still parse-and-clamps,
        // and a fresh insert still validates.
        for (wheel, randomize) in [(5_000, 250), (-5_000, -5), (i32::MIN, i32::MAX)] {
            let mut cmd = MouseCommand {
                mouse_x: 10,
                mouse_event_code: MouseEventCodes::Wheel,
                wheel_delta: wheel,
                randomize_coordinates_by: randomize,
                ..Default::default()
            };
            let mut draft = MouseDraft::load(&cmd).unwrap();
            // Sibling edit only: X changes, wheel/randomize untouched.
            draft.x_text = "42".to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.mouse_x, 42);
            assert_eq!(cmd.wheel_delta, wheel, "wheel={wheel}");
            assert_eq!(cmd.randomize_coordinates_by, randomize, "rand={randomize}");
            assert!(
                cmd.to_line().contains(&wheel.to_string()),
                "{}",
                cmd.to_line()
            );
        }

        // Editing wheel/randomize themselves opts back into the
        // field bounds: in-bound saves verbatim, out-of-bound typed
        // text clamps.
        let mut cmd = MouseCommand {
            mouse_event_code: MouseEventCodes::HorizontalWheel,
            wheel_delta: 5_000,
            randomize_coordinates_by: 250,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.wheel_delta_text = "-3".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.wheel_delta, -3);
        assert_eq!(cmd.randomize_coordinates_by, 250);
        draft.wheel_delta_text = "5000".to_string();
        draft.randomize_text = "-5".to_string();
        assert_eq!(
            draft.apply(&mut cmd),
            Err(DialogReject::InvalidNumber("Randomize"))
        );
        assert_eq!(cmd.wheel_delta, -3);
        assert_eq!(cmd.randomize_coordinates_by, 250);
        draft.randomize_text = "42".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.wheel_delta, 1_000);
        assert_eq!(cmd.randomize_coordinates_by, 42);

        // Fresh insert (stored values in range): typed out-of-bound
        // text still clamps to the field bounds.
        let mut cmd = MouseCommand {
            mouse_event_code: MouseEventCodes::Wheel,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.wheel_delta_text = "5000".to_string();
        draft.randomize_text = "250".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.wheel_delta, 1_000);
        assert_eq!(cmd.randomize_coordinates_by, 100);
    }

    #[test]
    fn mouse_apply_move_clears_ignore_coordinates() {
        // Switching a click-at-cursor command to Move left the
        // ignore box checked but disabled (as were X/Y and the
        // radios), so OK saved a Move that ignores its coordinates
        // and does nothing at playback. Saving Move clears the
        // flag, for the plain name and the numeric discriminant
        // alike; other events keep it.
        for event_text in ["Move", "512"] {
            let mut cmd = MouseCommand {
                mouse_x: 100,
                mouse_y: -50,
                use_current_position_ignore_xy: true,
                ..Default::default()
            };
            let mut draft = MouseDraft::load(&cmd).unwrap();
            draft.event_text = event_text.to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.mouse_event_code, MouseEventCodes::Move);
            assert!(
                !cmd.use_current_position_ignore_xy,
                "event_text={event_text:?}"
            );
            assert_eq!((cmd.mouse_x, cmd.mouse_y), (100, -50));
        }

        let mut cmd = MouseCommand {
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        let draft = MouseDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert!(cmd.use_current_position_ignore_xy);
    }

    #[test]
    fn mouse_stored_move_ignore_coordinates_survives_untouched_ok() {
        // A hand-edited file can store Move with the ignore flag
        // set; playback then does nothing (Move only positions
        // the cursor, and positioning is skipped). The dialog
        // shows the box checked and keeps it uncheckable, so an
        // untouched OK — or one editing only a sibling field —
        // must not silently clear the flag and turn the inert
        // command into a real cursor move. Explicitly unchecking
        // the box still clears it, and switching another event
        // to Move still clears it (see
        // `mouse_apply_move_clears_ignore_coordinates`).
        let line = "Mouse : 100 : -50 : Move : 0 : 1 : 0";
        let mut cmd = MouseCommand {
            mouse_x: 100,
            mouse_y: -50,
            mouse_event_code: MouseEventCodes::Move,
            use_current_position_ignore_xy: true,
            ..Default::default()
        };
        assert_eq!(cmd.to_line(), line);
        let mut draft = MouseDraft::load(&cmd).unwrap();
        assert!(draft.use_current_coords);
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.to_line(), line);

        // A sibling-only edit keeps the stored flag too.
        draft.randomize_text = "5".to_string();
        draft.apply(&mut cmd).unwrap();
        assert!(cmd.use_current_position_ignore_xy);
        assert_eq!(cmd.randomize_coordinates_by, 5);

        // Explicitly unchecking opts back into the clearing write.
        draft.use_current_coords = false;
        draft.apply(&mut cmd).unwrap();
        assert!(!cmd.use_current_position_ignore_xy);
    }

    #[test]
    fn combo_index_for_text_matches_case_insensitively_or_minus_one() {
        // Audit E3: after a list refresh the index must follow the
        // current text, not stay at the stale position.
        let items = vec!["Alpha".to_string(), "Beta".to_string()];
        assert_eq!(combo_index_for_text(&items, "beta"), 1);
        assert_eq!(combo_index_for_text(&items, "Gamma"), -1);
        assert_eq!(combo_index_for_text(&[], "Alpha"), -1);
        // Deliberately NOT folded like Find/type-ahead: the combo
        // text is stored data (a window/process pattern), and a
        // preselected index syncs the field text from the list
        // item, so matching a space-separator / decomposed /
        // invisible spelling would silently rewrite the stored
        // pattern on refresh or a no-op OK (the GOTO preselect
        // rule). Those spellings stay unselected, text verbatim.
        let items = vec!["Log Off".to_string(), "Caf\u{e9}".to_string()];
        assert_eq!(combo_index_for_text(&items, "Log\u{a0}Off"), -1);
        assert_eq!(combo_index_for_text(&items, "Cafe\u{301}"), -1);
        assert_eq!(combo_index_for_text(&items, "Log\u{200b} Off"), -1);
        assert_eq!(combo_index_for_text(&items, "log off"), 0);
    }

    #[test]
    fn process_combo_preselect_is_case_exact_in_regex_mode() {
        // The process matcher compiles a regex pattern
        // case-sensitively (unanchored), unlike window captions
        // whose regex is case-insensitive. A stored `notepad`
        // beside a listed `Notepad` therefore substring-matches
        // different process names (`notepad-helper`, not
        // `Notepad-helper`) than the listed spelling. The combo
        // syncs its text from the preselected index, so the old
        // case-insensitive preselect rewrote the pattern on open
        // (and on list refresh) and an untouched OK stored the
        // listed spelling. Regex mode preselects exact only.
        let items = vec!["Notepad".to_string(), "svchost".to_string()];
        assert_eq!(combo_index_for_text(&items, "notepad"), 0);
        assert_eq!(process_combo_index_for_text(&items, "notepad", true), -1);
        // An exact spelling still preselects in regex mode, and a
        // stored value absent from the list stays unselected.
        assert_eq!(process_combo_index_for_text(&items, "Notepad", true), 0);
        assert_eq!(process_combo_index_for_text(&items, "missing", true), -1);
        // Regex off: playback matching is case-insensitive
        // (exact-name fold plus wildcard), so the
        // case-insensitive preselect is equivalent and stays.
        assert_eq!(process_combo_index_for_text(&items, "notepad", false), 0);
        assert_eq!(process_combo_index_for_text(&items, "missing", false), -1);
    }

    #[test]
    fn window_combo_preselect_is_case_exact_in_regex_mode() {
        // Window-caption regex compiles case-insensitively, but
        // that folding covers literal letters only: escape-letter
        // case is syntax (`\d` digit vs `\D` non-digit, `\b` vs
        // `\B`, `\A` vs `\a`), and an inline `(?-i)` group makes
        // even literal case significant. A stored pattern
        // `report \d` beside a listed title `Report \D` therefore
        // matches different titles than the listed spelling. The
        // combo syncs its text from the preselected index, so the
        // old case-insensitive preselect rewrote the pattern on
        // open (and on list refresh) and an untouched OK stored
        // the listed spelling, flipping the escape. Regex mode
        // preselects exact only.
        let items = vec!["Report \\D".to_string(), "Notepad".to_string()];
        assert_eq!(combo_index_for_text(&items, "report \\d"), 0);
        assert_eq!(window_combo_index_for_text(&items, "report \\d", true), -1);
        // Plain-letter case is folded by the matcher, but the
        // preselect cannot tell a plain pattern from one whose
        // case is syntax, so regex mode stays exact-only there
        // too; explicitly picking the listed item still stores it.
        assert_eq!(window_combo_index_for_text(&items, "notepad", true), -1);
        // An exact spelling still preselects in regex mode, and a
        // stored value absent from the list stays unselected.
        assert_eq!(window_combo_index_for_text(&items, "Report \\D", true), 0);
        assert_eq!(window_combo_index_for_text(&items, "missing", true), -1);
        // Regex off: playback matching is case-insensitive
        // (exact-title fold plus the wildcard matcher, escapes
        // included as literal text), so the case-insensitive
        // preselect is equivalent and stays.
        assert_eq!(window_combo_index_for_text(&items, "report \\d", false), 0);
        assert_eq!(window_combo_index_for_text(&items, "missing", false), -1);
    }

    #[test]
    fn regex_toggle_after_open_keeps_stored_spelling() {
        // The regex-off preselect is case-insensitive and the
        // combo syncs its text from the preselected index, so
        // opening WAIT FOR WINDOW on a stored `report \d` beside
        // a listed `Report \D` already shows the listed spelling.
        // Toggling regex on after open must apply to the stored
        // spelling the user loaded, not flip the escape to the
        // listed one on an otherwise untouched OK. Same for the
        // process dialog, whose regex compiles case-sensitively.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "report \\d".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "Report \\D".to_string(); // preselect sync
        draft.treat_as_regex = true; // toggled after open
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "report \\d");
        assert!(cmd.treat_as_regex);

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad".to_string();
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.process_name_text = "Notepad".to_string(); // preselect sync
        draft.treat_as_regex = true;
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "notepad");
        assert!(cmd.treat_as_regex);

        // Regex staying off keeps the equivalent listed spelling,
        // a genuinely different text still wins when regex is
        // switched on, and a case-only edit made while regex was
        // already on (exact preselect, so no sync rewrite to
        // undo) still stores the edited spelling.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "report \\d".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "Report \\D".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "Report \\D");
        assert!(!cmd.treat_as_regex);

        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "report \\d".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "summary \\d".to_string();
        draft.treat_as_regex = true;
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "summary \\d");

        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "report \\d".to_string();
        cmd.treat_as_regex = true;
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "Report \\D".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "Report \\D");
        assert!(cmd.treat_as_regex);
    }

    #[test]
    fn regex_toggle_cycle_refresh_keeps_stored_spelling() {
        // Toggle cycle: the dialog loads with regex ON and a
        // stored `report \d` beside a listed `Report \D`, so the
        // exact preselect leaves the field untouched. Toggling
        // regex OFF and refreshing the list must not preselect
        // case-insensitively then — the combo syncs its text
        // from the index, and toggling back ON + OK would store
        // the listed spelling as the pattern (the apply-time
        // restore only covers regex newly enabled against the
        // stored flag, which is already on here), flipping the
        // escape. The refresh preselect therefore stays exact
        // whenever the dialog loaded in regex mode, whatever the
        // checkbox currently says. Same for process names, whose
        // regex compiles case-sensitively.
        let titles = vec!["Report \\D".to_string(), "Notepad".to_string()];
        assert_eq!(
            window_combo_refresh_index(&titles, "report \\d", true, false),
            -1
        );
        assert_eq!(
            window_combo_refresh_index(&titles, "report \\d", true, true),
            -1
        );
        // An exact spelling still preselects on refresh, and a
        // dialog that loaded with regex off keeps the equivalent
        // case-insensitive preselect (toggling on afterwards is
        // covered by the apply-time restore above).
        assert_eq!(
            window_combo_refresh_index(&titles, "Report \\D", true, false),
            0
        );
        assert_eq!(
            window_combo_refresh_index(&titles, "report \\d", false, false),
            0
        );
        assert_eq!(
            window_combo_refresh_index(&titles, "report \\d", false, true),
            -1
        );

        let names = vec!["Notepad".to_string(), "svchost".to_string()];
        assert_eq!(
            process_combo_refresh_index(&names, "notepad", true, false),
            -1
        );
        assert_eq!(
            process_combo_refresh_index(&names, "Notepad", true, false),
            0
        );
        assert_eq!(
            process_combo_refresh_index(&names, "notepad", false, false),
            0
        );

        // End to end: refresh left the field untouched, so the
        // cycle OFF -> refresh -> ON -> OK stores the loaded
        // pattern verbatim.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "report \\d".to_string();
        cmd.treat_as_regex = true;
        let draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "report \\d");
        assert!(cmd.treat_as_regex);

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad".to_string();
        cmd.treat_as_regex = true;
        let draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "notepad");
        assert!(cmd.treat_as_regex);

        // Source pin (the callbacks need a live window): every
        // refresh handler in the window/process family goes
        // through the refresh preselect — WAIT FOR WINDOW /
        // WAIT FOR PROCESS here (plus the two definitions), and
        // CLOSE / SWITCH / MOVE WINDOW, IF WINDOW EXISTS / IN
        // FOCUS and IF PROCESS EXISTS in dialogs_edit2.
        for (file, expected) in [("dialogs_edit1.rs", 4), ("dialogs_edit2.rs", 6)] {
            let src = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("src")
                    .join(file),
            )
            .unwrap();
            let src = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
            assert_eq!(
                src.matches("_combo_refresh_index(").count(),
                expected,
                "{file} refresh handlers must use the refresh preselect"
            );
        }
    }

    // ----- Delay -----

    #[test]
    fn delay_hms_roundtrip() {
        assert_eq!(delay_hms_from_ms(3_723_004), (1, 2, 3, 4));
        assert_eq!(delay_ms_from_hms(1, 2, 3, 4), 3_723_004);
        // >100h clamps the hours field like tbHH.Value does
        // (400000s = 111h6m40s -> hh shows the clamped 100).
        assert_eq!(delay_hms_from_ms(400_000_000), (100, 6, 40, 0));
    }

    #[test]
    fn delay_resync_ms_to_hms() {
        let prev = DelayDraft {
            ms_text: "0".to_string(),
            hh_text: "0".to_string(),
            mm_text: "0".to_string(),
            ss_text: "0".to_string(),
            mss_text: "0".to_string(),
            randomize: false,
            randomize_ms_text: "0".to_string(),
        };
        let mut cur = prev.clone();
        cur.ms_text = "3723004".to_string();
        assert!(delay_resync(&mut cur, &prev));
        assert_eq!(cur.hh_text, "1");
        assert_eq!(cur.mm_text, "2");
        assert_eq!(cur.ss_text, "3");
        assert_eq!(cur.mss_text, "4");
    }

    #[test]
    fn delay_resync_hms_to_ms() {
        let mut cur = DelayDraft {
            ms_text: "0".to_string(),
            hh_text: "1".to_string(),
            mm_text: "2".to_string(),
            ss_text: "3".to_string(),
            mss_text: "4".to_string(),
            randomize: false,
            randomize_ms_text: "0".to_string(),
        };
        let prev = cur.clone();
        cur.hh_text = "5".to_string();
        assert!(delay_resync(&mut cur, &prev));
        // 5*3600000 + 2*60000 + 3*1000 + 4
        assert_eq!(cur.ms_text, "18123004");
    }

    #[test]
    fn delay_load_unchecked_randomize_shows_stored_amount() {
        let cmd = DelayCommand {
            pause_in_milliseconds: 1500,
            randomize: false,
            randomize_milliseconds: 500,
        };
        let draft = DelayDraft::load(&cmd).unwrap();
        assert_eq!(draft.ms_text, "1500");
        assert_eq!(draft.hh_text, "0");
        assert_eq!(draft.mm_text, "0");
        assert_eq!(draft.ss_text, "1");
        assert_eq!(draft.mss_text, "500");
        assert_eq!(draft.randomize_ms_text, "500");

        // Applying keeps the inactive stored amount.
        let mut cmd2 = cmd;
        draft.apply(&mut cmd2).unwrap();
        assert_eq!(cmd2.randomize_milliseconds, 500);
    }

    #[test]
    fn delay_unchecked_randomize_amount_survives_untouched_ok() {
        // The loader stores a randomize amount even when the flag
        // is off (`DELAY : 1500 : 0 : 500`), but load showed 0 in
        // the disabled field and an untouched OK — or editing only
        // the base delay — silently rewrote the stored amount to
        // 0, so checking Randomize later (here or after reopening)
        // lost it. The inactive amount is preserved like the
        // REPEAT inactive limit; an out-of-range amount displays
        // clamped and likewise survives while still unchecked,
        // while checking the box opts into the displayed bound
        // instead of saving a value the editor then refuses.
        let mut cmd = DelayCommand {
            pause_in_milliseconds: 1500,
            randomize: false,
            randomize_milliseconds: 500,
        };
        let mut draft = DelayDraft::load(&cmd).unwrap();
        assert_eq!(draft.randomize_ms_text, "500");
        draft.ms_text = "2000".to_string();
        draft.ss_text = "2".to_string();
        draft.mss_text = "0".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 2000);
        assert_eq!(cmd.randomize_milliseconds, 500);

        // Checking Randomize with the shown amount saves it.
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.randomize = true;
        draft.apply(&mut cmd).unwrap();
        assert!(cmd.randomize);
        assert_eq!(cmd.randomize_milliseconds, 500);

        for stored in [200_000_000, -5] {
            let mut cmd = DelayCommand {
                pause_in_milliseconds: 1000,
                randomize: false,
                randomize_milliseconds: stored,
            };
            let draft = DelayDraft::load(&cmd).unwrap();
            assert_eq!(
                draft.randomize_ms_text,
                stored.clamp(0, 100_000_000).to_string()
            );
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.randomize_milliseconds, stored);

            // Enabling Randomize without editing the clamped text
            // saves the displayed bound, never the out-of-range
            // stored value the editor would then refuse to reopen.
            let mut draft = DelayDraft::load(&cmd).unwrap();
            draft.randomize = true;
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.randomize_milliseconds, stored.clamp(0, 100_000_000));
            assert!(DelayDraft::load(&cmd).is_some());
        }
    }

    #[test]
    fn wait_user_untouched_empty_chord_and_stray_mods_survive_ok() {
        // A stored hotkey-mode WAIT FOR USER with an empty chord
        // (`WAIT FOR USER : 0 : 0 : 0 : 5000`) loads as stored;
        // editing only the timeout must not wedge OK on the
        // untouched empty chord. Clearing a valid chord, or
        // switching into hotkey mode with none, still rejects
        // (see `wait_user_hotkey_mode_rejects_empty_chord`).
        for stored_vk in [0, -5] {
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = false;
            cmd.key = stored_vk;
            cmd.modifiers = HotkeyModifiers(0);
            cmd.pause_in_milliseconds = 5000;
            let mut draft = WaitForUserDraft::load(&cmd).unwrap();
            draft.timeout_text = "250".to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.key, stored_vk);
            assert_eq!(cmd.pause_in_milliseconds, 250);
        }

        // Stray modifier bits outside Alt/Ctrl/Shift/Win round-trip
        // in the file and playback arms only the canonical mask,
        // but the capture control drops the stray bits on load —
        // an untouched OK must not silently rewrite the stored
        // modifiers to the canonical form. Capturing a different
        // modifier set still wins.
        for stored_mods in [0x4002, -1] {
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = false;
            cmd.key = 65;
            cmd.modifiers = HotkeyModifiers(stored_mods);
            let mut draft = WaitForUserDraft::load(&cmd).unwrap();
            // As the form returns it: stray bits dropped.
            draft.hotkey_mods = HotkeyModifiers(stored_mods).canonical().0;
            draft.timeout_text = "250".to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.modifiers.0, stored_mods);
            assert_eq!(cmd.pause_in_milliseconds, 250);

            let mut draft = WaitForUserDraft::load(&cmd).unwrap();
            draft.hotkey_mods = HotkeyModifiers::ALT.0;
            if HotkeyModifiers(stored_mods).canonical() != HotkeyModifiers::ALT {
                draft.apply(&mut cmd).unwrap();
                assert_eq!(cmd.modifiers, HotkeyModifiers::ALT);
            }
        }
    }

    #[test]
    fn delay_apply_rejects_garbage() {
        let mut cmd = DelayCommand {
            pause_in_milliseconds: 0,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.hh_text = "abc".to_string();
        assert!(matches!(
            draft.apply(&mut cmd),
            Err(DialogReject::InvalidNumber(_))
        ));
    }

    #[test]
    fn delay_apply_ignores_garbage_randomize_when_unchecked() {
        // Audit E4: tbRandomizeMS disabled while unchecked — garbage
        // falls back to the stored amount instead of trapping OK;
        // the same garbage with Randomize checked still rejects.
        let mut cmd = DelayCommand {
            pause_in_milliseconds: 100,
            randomize: false,
            randomize_milliseconds: 500,
        };
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.randomize_ms_text = "abc".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.randomize_milliseconds, 500);

        draft.randomize = true;
        assert!(matches!(
            draft.apply(&mut cmd),
            Err(DialogReject::InvalidNumber(_))
        ));
    }

    #[test]
    fn mouse_randomize_negative_or_sub_one_fraction_rejects() {
        // 0 randomize is the deliberate exact-coordinate value, so
        // a typed negative clamping to 0 (or a fraction in (0, 1)
        // truncating to 0) silently dropped the randomization
        // instead of rejecting like garbage. Explicit 0 still
        // saves, fractions at or above 1 still truncate, and
        // over-max still clamps.
        let mut cmd = MouseCommand {
            randomize_coordinates_by: 5,
            ..Default::default()
        };
        for bad in ["-5", "-0.5", "0.5"] {
            let mut draft = MouseDraft::load(&cmd).unwrap();
            draft.randomize_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Randomize")),
                "input {bad:?}"
            );
            assert_eq!(cmd.randomize_coordinates_by, 5);
        }
        let mut draft = MouseDraft::load(&cmd).unwrap();
        draft.randomize_text = "0".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.randomize_coordinates_by, 0);
        draft.randomize_text = "1.9".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.randomize_coordinates_by, 1);
        draft.randomize_text = "250".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.randomize_coordinates_by, 100);
    }

    #[test]
    fn delay_negative_or_sub_one_fraction_rejects_instead_of_zero() {
        // 0 is the deliberate no-delay / no-randomize value (the
        // bulk-delay field already rejects this), so a typed
        // negative or a fraction in (0, 1) in the delay, a synced
        // component, or the randomize amount must reject like
        // garbage instead of silently storing 0. The live resync
        // must not rewrite such text to "0" before OK either.
        let mut cmd = DelayCommand {
            pause_in_milliseconds: 1500,
            randomize: true,
            randomize_milliseconds: 500,
        };
        for bad in ["-5", "0.5"] {
            let mut draft = DelayDraft::load(&cmd).unwrap();
            draft.ms_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Milliseconds")),
                "ms {bad:?}"
            );
            let mut draft = DelayDraft::load(&cmd).unwrap();
            draft.randomize_ms_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Random milliseconds")),
                "randomize {bad:?}"
            );
            assert_eq!(cmd.pause_in_milliseconds, 1500);
            assert_eq!(cmd.randomize_milliseconds, 500);
        }
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.hh_text = "-1".to_string();
        assert_eq!(
            draft.apply(&mut cmd),
            Err(DialogReject::InvalidNumber("Hours"))
        );
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.ss_text = "0.5".to_string();
        assert_eq!(
            draft.apply(&mut cmd),
            Err(DialogReject::InvalidNumber("Seconds"))
        );

        // Resync leaves the offending text in place for OK to
        // reject, instead of clamping it to a displayed 0.
        let prev = DelayDraft::load(&cmd).unwrap();
        for (edit, text) in [("ms", "-5"), ("ms", "0.5"), ("hh", "-1"), ("ss", "0.5")] {
            let mut cur = prev.clone();
            match edit {
                "ms" => cur.ms_text = text.to_string(),
                "hh" => cur.hh_text = text.to_string(),
                _ => cur.ss_text = text.to_string(),
            }
            assert!(!delay_resync(&mut cur, &prev), "{edit} {text:?}");
            let kept = match edit {
                "ms" => &cur.ms_text,
                "hh" => &cur.hh_text,
                _ => &cur.ss_text,
            };
            assert_eq!(kept, text);
        }

        // Explicit 0 still saves; fractions at or above 1 truncate.
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.ms_text = "0".to_string();
        draft.hh_text = "0".to_string();
        draft.mm_text = "0".to_string();
        draft.ss_text = "0".to_string();
        draft.mss_text = "0".to_string();
        draft.randomize_ms_text = "5.9".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 0);
        assert_eq!(cmd.randomize_milliseconds, 5);

        // The disabled randomize field still cannot wedge OK:
        // leftover negative text falls back to the stored amount,
        // like leftover garbage.
        let mut cmd = DelayCommand {
            pause_in_milliseconds: 100,
            randomize: false,
            randomize_milliseconds: 500,
        };
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.randomize_ms_text = "-5".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.randomize_milliseconds, 500);
    }

    // ----- WaitForWindow -----

    #[test]
    fn wait_window_load_apply_and_blank_reject() {
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad".to_string();
        cmd.exists = false;
        cmd.pause_in_milliseconds = 5000;
        cmd.treat_as_regex = true;

        let draft = WaitForWindowDraft::load(&cmd).unwrap();
        assert_eq!(draft.wait_index, 1);
        assert_eq!(draft.timeout_text, "5000");

        let mut draft2 = draft.clone();
        draft2.window_title_text = "   ".to_string();
        assert_eq!(
            draft2.apply(&mut cmd),
            Err(DialogReject::MessageFocused {
                text: "Enter a window title please",
                focus: "windows",
            })
        );

        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "Notepad");
        assert!(!cmd.exists);
        assert_eq!(cmd.pause_in_milliseconds, 5000);
        assert!(cmd.treat_as_regex);
    }

    #[test]
    fn wait_window_ignorable_only_caption_rejected() {
        // Playback treats a caption of only collation-ignorable
        // chars (soft hyphen, zero-width space, BOM/word joiner)
        // as blank and errors; the dialog's old trim check let
        // it save. Reject it at edit time like a blank title,
        // leaving the command untouched — including when a
        // pasted CR rides along (normalisation strips it).
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad".to_string();
        let draft = WaitForWindowDraft::load(&cmd).unwrap();
        for title in ["\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}", "\u{AD}\r"] {
            let mut blank = draft.clone();
            blank.window_title_text = title.to_string();
            assert_eq!(
                blank.apply(&mut cmd),
                Err(DialogReject::MessageFocused {
                    text: "Enter a window title please",
                    focus: "windows",
                }),
                "title {title:?} must be rejected"
            );
            assert_eq!(cmd.window_caption, "Notepad");
        }
        // Ignorables around a real title, and an explicit
        // match-any spelling, stay saveable verbatim.
        for title in [" \u{AD}Notepad\u{200B} ", ".*"] {
            let mut ok = draft.clone();
            ok.window_title_text = title.to_string();
            ok.apply(&mut cmd).unwrap();
            assert_eq!(cmd.window_caption, title);
        }
    }

    #[test]
    fn wait_window_timeout_clamps() {
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "x".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.timeout_text = "99999999".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 1_000_000);
    }

    #[test]
    fn sort_titles_is_case_insensitive() {
        let sorted = sort_titles(vec![
            "zebra".to_string(),
            "Apple".to_string(),
            "banana".to_string(),
        ]);
        assert_eq!(sorted, vec!["Apple", "banana", "zebra"]);
    }

    // ----- WaitForProcess -----

    #[test]
    fn wait_process_blank_reject_and_apply() {
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad".to_string();
        let draft = WaitForProcessDraft::load(&cmd).unwrap();
        assert_eq!(draft.wait_index, 0);

        let mut blank = draft.clone();
        blank.process_name_text = String::new();
        assert_eq!(
            blank.apply(&mut cmd),
            Err(DialogReject::MessageFocused {
                text: "Enter a process name please",
                focus: "processes",
            })
        );

        // ".exe" alone (any case, whitespace around it) strips to
        // the empty pattern at playback, which matches every
        // process — reject it like a blank name, untouched.
        for name in [".exe", ".EXE", " .exe", ".exe\r"] {
            let mut blank = draft.clone();
            blank.process_name_text = name.to_string();
            assert_eq!(
                blank.apply(&mut cmd),
                Err(DialogReject::MessageFocused {
                    text: "Enter a process name please",
                    focus: "processes",
                }),
                "name {name:?} must be rejected"
            );
            assert_eq!(cmd.process_name, "notepad");
        }

        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "notepad");
    }

    #[test]
    fn wait_window_and_process_reject_line_break_names() {
        // A title/process name picked from the combo can carry a
        // real line break, which the line-based macro file cannot
        // store: `single_line_text` silently rewrote `\n` to a
        // space and stripped a lone `\r`, so the stored pattern
        // could wait on a different window/process than the one
        // picked (with timeout 0, forever). Reject it like the
        // other caption drafts, leaving the command untouched;
        // the pasted-CRLF artefact (`\r` + the space the editor
        // substituted for `\n`) still collapses, and a stored
        // value already carrying a lone `\r` stays verbatim on an
        // untouched OK.
        for bad in ["a\nb", "a\r\nb", "title\n", "a\rb", "title\r", "\rtitle"] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "orig".to_string();
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.window_title_text = bad.to_string();
            assert!(
                matches!(
                    draft.apply(&mut cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "windows",
                        ..
                    })
                ),
                "caption {bad:?} must be rejected"
            );
            assert_eq!(cmd.window_caption, "orig");

            let mut cmd = WaitForProcessCommand::new();
            cmd.process_name = "orig".to_string();
            let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
            draft.process_name_text = bad.to_string();
            assert!(
                matches!(
                    draft.apply(&mut cmd),
                    Err(DialogReject::MessageFocused {
                        focus: "processes",
                        ..
                    })
                ),
                "process {bad:?} must be rejected"
            );
            assert_eq!(cmd.process_name, "orig");
        }

        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "orig".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "My\r App".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "My App");

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "orig".to_string();
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.process_name_text = "note\r pad".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "note pad");

        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "My\rApp".to_string();
        let draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "My\rApp");

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "note\rpad".to_string();
        let draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "note\rpad");
    }

    #[test]
    fn wait_pasted_crlf_survives_save_reload() {
        // Pasting CRLF text into the single-line caption/process combo:
        // Slint turns `\n` into a space but keeps the `\r`. A stored raw
        // `\r` splits the saved `.mcr` line on reload (the loader splits
        // on a lone `\r` too), truncating the caption/process name.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "old".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "My\r App".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "My App");
        assert!(!cmd.to_line().contains('\r'), "{}", cmd.to_line());

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "old".to_string();
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.process_name_text = "note\r pad".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "note pad");
        assert!(!cmd.to_line().contains('\r'), "{}", cmd.to_line());
    }

    #[test]
    fn wait_untouched_crlf_caption_and_process_stay_verbatim() {
        // A stored caption/process name carrying CR/LF cannot be
        // held by the single-line field: the form hands the LF back
        // as a space (the CR stays), and commit normalisation then
        // used to overwrite the stored value with that mangled
        // spelling even when only the timeout/regex flag changed.
        // An untouched field keeps the stored value verbatim; a
        // field edited to a different value still wins.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "My\r\nApp".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "My\r App".to_string(); // as the form returns it
        draft.timeout_text = "250".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "My\r\nApp");
        assert_eq!(cmd.pause_in_milliseconds, 250);

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "note\npad".to_string();
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.process_name_text = "note pad".to_string(); // LF shown as a space
        draft.treat_as_regex = true;
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "note\npad");
        assert!(cmd.treat_as_regex);

        // Editing the field to a different caption replaces it.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "My\r\nApp".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "Other App".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "Other App");
    }

    #[test]
    fn wait_caption_rejects_unrepresentable_spellings() {
        // Titles escape only " : " -> " :: ": a literal " :: " reads
        // back as " : " (matching a different window/process after
        // reload), and a segment mimicking the WAIT mode
        // ("a : : appear") resolves positionally and truncates.
        // Both WAIT drafts must refuse those and leave the command
        // untouched. (The overlapping separator itself and a
        // trailing " :" reload exact now — see
        // `wait_caption_overlapping_separator_accepted_when_engine_exact`.)
        for bad in ["a :: b", "a : : appear", "a ::\nb"] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "orig".to_string();
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.window_title_text = bad.to_string();
            assert!(
                matches!(
                    draft.apply(&mut cmd),
                    Err(DialogReject::Message(_) | DialogReject::MessageFocused { .. })
                ),
                "title {bad:?} must be rejected"
            );
            assert_eq!(cmd.window_caption, "orig");

            let mut cmd = WaitForProcessCommand::new();
            cmd.process_name = "orig".to_string();
            let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
            draft.process_name_text = bad.to_string();
            assert!(
                matches!(
                    draft.apply(&mut cmd),
                    Err(DialogReject::Message(_) | DialogReject::MessageFocused { .. })
                ),
                "process {bad:?} must be rejected"
            );
            assert_eq!(cmd.process_name, "orig");
        }
        // Representable neighbours stay accepted verbatim: the
        // separator itself, "::" without both surrounding spaces, a
        // lone ":" (middle field), "a : :: b" (its escape unescapes
        // back to itself) and a literal "{#crlf#}" (not special in
        // titles).
        for ok in ["a : b", "a ::", ":: b", ":", "a : :: b", "x{#crlf#}y"] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "orig".to_string();
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.window_title_text = ok.to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.window_caption, ok);
        }
    }

    #[test]
    fn wait_caption_overlapping_separator_accepted_when_engine_exact() {
        // The engine anchors the WAIT tail to the last fields and
        // re-joins the caption, so "a : : b" (and a trailing " :"
        // at a non-default tail) reload exact and must be
        // enterable; a segment that mimics the mode field
        // ("a : : appear") still resolves positionally in the
        // engine and stays refused.
        for ok in ["a : : b", "a : : 1", "foo :"] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "orig".to_string();
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.window_title_text = ok.to_string();
            draft.timeout_text = "5000".to_string();
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.window_caption, ok);
            let line = cmd.to_line();
            let back = openrecorder_engine::mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(back[0].lock().unwrap().to_line(), line, "{ok:?}");
        }
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "orig".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "a : : appear".to_string();
        assert!(matches!(
            draft.apply(&mut cmd),
            Err(DialogReject::Message(_))
        ));
        assert_eq!(cmd.window_caption, "orig");
    }

    #[test]
    fn parse_wait_tail_tolerates_mode_case_and_padding_variants() {
        // Mirror of the engine's `wait_tail` tolerance: a
        // hand-authored mode field matches ASCII-case-insensitively
        // with padding trimmed, including the colon-merged spelling
        // and the overlapping-separator tail anchoring, so an
        // `Appear`/`APPEAR`/padded appear-wait is not read back as
        // disappear here. Unknown modes keep the disappear fallback.
        for (line, expected) in [
            (
                "WAIT FOR : Notepad : Appear : 5000 : 0",
                ("Notepad", true, 5000, false),
            ),
            (
                "WAIT FOR : Notepad : APPEAR : 0 : 1",
                ("Notepad", true, 0, true),
            ),
            (
                "WAIT FOR PROCESS : notepad :  appear  : 100 : 0",
                ("notepad", true, 100, false),
            ),
            (
                "WAIT FOR : Notepad : Disappear : 5000 : 0",
                ("Notepad", false, 5000, false),
            ),
            // Caption ending in " :" merges its colon into the mode
            // field; the merged spelling gets the same tolerance.
            (
                "WAIT FOR : Notepad : : Appear : 5000 : 0",
                ("Notepad :", true, 5000, false),
            ),
            (
                "WAIT FOR : Notepad : :  DISAPPEAR  : 5000 : 0",
                ("Notepad :", false, 5000, false),
            ),
            // Overlapping-separator caption anchoring on the tail.
            (
                "WAIT FOR : a :: : b : Appear : 5000 : 0",
                ("a : : b", true, 5000, false),
            ),
            // Genuinely unknown modes keep the disappear fallback.
            (
                "WAIT FOR : Notepad : vanish : 5000 : 0",
                ("Notepad", false, 5000, false),
            ),
        ] {
            let fields = split_mcr_line(line);
            let (caption, exists, ms, regex) =
                parse_wait_tail(&fields).unwrap_or_else(|| panic!("`{line}`"));
            assert_eq!((caption.as_str(), exists, ms, regex), expected, "`{line}`");
        }
        // A caption segment mimicking a variant mode resolves
        // positionally in the engine (no tail anchoring), so the
        // representability check must refuse it just like the
        // canonical "a : : appear" spelling.
        for bad in ["a : : Appear", "a : : APPEAR", "a : :  appear "] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "orig".to_string();
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.window_title_text = bad.to_string();
            assert!(
                matches!(draft.apply(&mut cmd), Err(DialogReject::Message(_))),
                "title {bad:?} must be rejected"
            );
            assert_eq!(cmd.window_caption, "orig");
        }
    }

    #[test]
    fn wait_trailing_colon_ok_at_any_tail() {
        // A caption/name ending in `" :"` loaded from the
        // sacrificial line ending is carried exactly at the
        // default tail (appear, timeout 0, regex off), and the
        // loader returns the merged colon at a non-default tail
        // too, so neither an untouched OK nor a tail edit traps
        // the dialog; the written line reloads as itself.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad :".to_string();
        let draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "Notepad :");

        for edit in ["timeout", "disappear", "regex"] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "Notepad :".to_string();
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            match edit {
                "timeout" => draft.timeout_text = "5000".to_string(),
                "disappear" => draft.wait_index = 1,
                _ => draft.treat_as_regex = true,
            }
            draft.apply(&mut cmd).unwrap();
            assert_eq!(cmd.window_caption, "Notepad :", "{edit}");
            let line = cmd.to_line();
            let back = openrecorder_engine::mcr::parse_commands(&format!("{line}\n")).unwrap();
            assert_eq!(back[0].lock().unwrap().to_line(), line, "{edit}");
        }

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad :".to_string();
        let draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "notepad :");
    }

    #[test]
    fn wait_drafts_reject_nul_caption_and_process() {
        // A NUL round-trips save/reload (the caption is a middle
        // field, head/middle/tail alike) but no window title or
        // process name contains one, so the stored wait could
        // never match — with timeout 0 it would wait forever.
        // Both WAIT drafts refuse it in either mode, leaving the
        // command untouched.
        for bad in ["\0orig", "or\0ig", "orig\0", "\0"] {
            for regex in [false, true] {
                let mut cmd = WaitForWindowCommand::new();
                cmd.window_caption = "orig".to_string();
                let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
                draft.window_title_text = bad.to_string();
                draft.treat_as_regex = regex;
                assert!(
                    matches!(draft.apply(&mut cmd), Err(DialogReject::Message(_))),
                    "title {bad:?} regex={regex} must be rejected"
                );
                assert_eq!(cmd.window_caption, "orig");

                let mut cmd = WaitForProcessCommand::new();
                cmd.process_name = "orig".to_string();
                let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
                draft.process_name_text = bad.to_string();
                draft.treat_as_regex = regex;
                assert!(
                    matches!(draft.apply(&mut cmd), Err(DialogReject::Message(_))),
                    "process {bad:?} regex={regex} must be rejected"
                );
                assert_eq!(cmd.process_name, "orig");
            }
        }
    }

    #[test]
    fn wait_drafts_reject_stored_nul_on_untouched_ok() {
        // A stored NUL caption/name (hand-edited file) must not
        // survive an untouched OK — or an edit to only the
        // timeout — silently: it can never match at playback.
        // The line-break spelling matters: a stored value
        // carrying both CRLF and a NUL normalises differently
        // from its stored form, so it counted as "preserved"
        // and skipped the gated representability check that
        // carried the NUL refusal. A preserved CRLF alone
        // stays accepted (see
        // `wait_untouched_crlf_caption_and_process_stay_verbatim`).
        for (stored, field) in [
            ("My App\0", "My App\0"),
            ("My\r\nApp\0", "My App\0"),
            ("My\nApp\0", "My App\0"),
        ] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = stored.to_string();
            cmd.pause_in_milliseconds = 1000;
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.window_title_text = field.to_string(); // as the form returns it
            draft.timeout_text = "2000".to_string(); // other-field edit
            assert!(
                matches!(draft.apply(&mut cmd), Err(DialogReject::Message(_))),
                "stored caption {stored:?} must be rejected"
            );
            assert_eq!(cmd.window_caption, stored);
            assert_eq!(cmd.pause_in_milliseconds, 1000);

            let mut cmd = WaitForProcessCommand::new();
            cmd.process_name = stored.to_string();
            cmd.pause_in_milliseconds = 1000;
            let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
            draft.process_name_text = field.to_string();
            draft.timeout_text = "2000".to_string();
            assert!(
                matches!(draft.apply(&mut cmd), Err(DialogReject::Message(_))),
                "stored process {stored:?} must be rejected"
            );
            assert_eq!(cmd.process_name, stored);
            assert_eq!(cmd.pause_in_milliseconds, 1000);
        }
    }

    #[test]
    fn wait_drafts_accept_regex_nul_alternation() {
        // A stored regex with a NUL-free top-level alternation
        // branch can match through that branch (like the escape
        // spelling), so an untouched OK — or a timeout-only
        // edit — is not trapped by the NUL refusal. Switching
        // regex mode off, or a pattern whose every branch
        // carries the NUL, stays refused.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad|\0x".to_string();
        cmd.treat_as_regex = true;
        cmd.pause_in_milliseconds = 1000;
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.timeout_text = "2000".to_string();
        assert!(draft.apply(&mut cmd).is_ok());
        assert_eq!(cmd.window_caption, "Notepad|\0x");
        assert_eq!(cmd.pause_in_milliseconds, 2000);

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad|\0x".to_string();
        cmd.treat_as_regex = true;
        cmd.pause_in_milliseconds = 1000;
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.timeout_text = "2000".to_string();
        assert!(draft.apply(&mut cmd).is_ok());
        assert_eq!(cmd.process_name, "notepad|\0x");

        for (caption, regex) in [("Notepad|\0x", false), ("a\0|b\0", true)] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = caption.to_string();
            cmd.treat_as_regex = regex;
            let draft = WaitForWindowDraft::load(&cmd).unwrap();
            assert!(
                matches!(draft.apply(&mut cmd), Err(DialogReject::Message(_))),
                "caption {caption:?} regex={regex} must be rejected"
            );
            assert_eq!(cmd.window_caption, caption);
        }
    }

    #[test]
    fn wait_regex_must_be_matchable_when_changed() {
        // Enabling regex mode (or editing the pattern) with an
        // invalid pattern used to save a WAIT that could never match
        // — with timeout 0 it waited forever on a typo. Reject and
        // leave the command untouched.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad".to_string();
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "[".to_string();
        draft.treat_as_regex = true;
        assert!(matches!(
            draft.apply(&mut cmd),
            Err(DialogReject::MessageFocused {
                focus: "windows",
                ..
            })
        ));
        assert_eq!(cmd.window_caption, "Notepad");
        assert!(!cmd.treat_as_regex);

        // The same text without regex mode is a literal caption.
        draft.treat_as_regex = false;
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.window_caption, "[");

        // A valid pattern in the engine's dialect (lookahead needs
        // the backtracking engine) saves fine.
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "(?=.*note).*".to_string();
        draft.treat_as_regex = true;
        draft.apply(&mut cmd).unwrap();
        assert!(cmd.treat_as_regex);

        // An unchanged stored unmatchable pattern does not trap an
        // unrelated edit (timeout): the loaded macro's condition
        // simply never fires, as before.
        cmd.window_caption = "[".to_string();
        cmd.treat_as_regex = true;
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.timeout_text = "5000".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 5000);
        // ...but editing that pattern to another invalid one rejects.
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        draft.window_title_text = "(".to_string();
        assert!(draft.apply(&mut cmd).is_err());
        assert_eq!(cmd.window_caption, "[");

        // Process names compile case-sensitively after the playback
        // ".exe" strip, so "foo[.exe" is the invalid pattern "foo[".
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad".to_string();
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        draft.process_name_text = "foo[.exe".to_string();
        draft.treat_as_regex = true;
        assert!(matches!(
            draft.apply(&mut cmd),
            Err(DialogReject::MessageFocused {
                focus: "processes",
                ..
            })
        ));
        assert_eq!(cmd.process_name, "notepad");
        draft.process_name_text = "note.*".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.process_name, "note.*");
    }

    // ----- WaitForUser -----

    #[test]
    fn wait_user_hotkey_mode_only_updates_key() {
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = 65;
        cmd.modifiers = HotkeyModifiers::CONTROL;
        cmd.pause_in_milliseconds = 1000;

        // Switch to "any activity": key/modifiers must be preserved .
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.wait_index = 0;
        draft.timeout_text = "2000".to_string();
        draft.apply(&mut cmd).unwrap();
        assert!(cmd.wait_for_anything);
        assert_eq!(cmd.pause_in_milliseconds, 2000);
        assert_eq!(cmd.key, 65);
        assert_eq!(cmd.modifiers, HotkeyModifiers::CONTROL);

        // Back to hotkey mode with new values.
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.wait_index = 1;
        draft.hotkey_vk = 66;
        draft.hotkey_mods = 2 | 4; // Ctrl+Shift
        draft.apply(&mut cmd).unwrap();
        assert!(!cmd.wait_for_anything);
        assert_eq!(cmd.key, 66);
        assert_eq!(cmd.modifiers.0, 6);
    }

    #[test]
    fn wait_user_hotkey_mode_rejects_empty_chord() {
        // Clearing the capture control (Backspace/Delete) leaves
        // vk 0; saving hotkey mode with it stored a resume key
        // playback can never register, so the wait silently
        // skipped. Reject and leave the command untouched.
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = 65;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.hotkey_vk = 0;
        assert!(draft.apply(&mut cmd).is_err());
        assert_eq!(cmd.key, 65);
        assert!(!cmd.wait_for_anything);

        // "Any activity" mode does not need a chord: the cleared
        // control must not wedge OK there.
        draft.wait_index = 0;
        draft.apply(&mut cmd).unwrap();
        assert!(cmd.wait_for_anything);
        assert_eq!(cmd.key, 65);
    }

    #[test]
    fn wait_user_hotkey_mode_rejects_unarmable_chord_when_enabled() {
        // Playback arms the resume chord only for an armable VK
        // (1..=255 except the Win keys 91/92 — see
        // `is_armable_hotkey_vk`); anything else skips the wait
        // entirely, exactly like the empty chord above. A stored
        // any-activity command can carry such a key (hand-edited
        // or shared macro file, where the capture control shows
        // it as "None"), so switching it into hotkey mode and
        // clicking OK must reject instead of storing a wait that
        // silently does nothing.
        for stored_vk in [91, 92, 256, 999] {
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = true;
            cmd.key = stored_vk;
            let mut draft = WaitForUserDraft::load(&cmd).unwrap();
            draft.wait_index = 1;
            assert!(
                draft.apply(&mut cmd).is_err(),
                "vk {stored_vk} must reject when hotkey mode is enabled"
            );
            assert!(cmd.wait_for_anything, "vk {stored_vk} left untouched");
            assert_eq!(cmd.key, stored_vk);
        }

        // A stored hotkey-mode command already carrying the
        // unarmable chord stays saveable for an unrelated edit,
        // like the stored empty chord: only enabling/changing
        // into it rejects.
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = 999;
        cmd.pause_in_milliseconds = 5000;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.timeout_text = "250".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.key, 999);
        assert_eq!(cmd.pause_in_milliseconds, 250);
    }

    #[test]
    fn wait_user_resume_chord_equal_to_abort_rejected_only_when_changed_or_enabled() {
        // Playback registers the resume chord before the abort
        // chord, so an identical chord resumes instead of
        // aborting and the abort hotkey is dead for the whole
        // wait. Changing the resume chord onto the abort chord
        // (or switching a stored abort chord into hotkey mode)
        // must reject and leave the command untouched.
        let abort_vk = 0x51; // Q
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = 65;
        cmd.modifiers = HotkeyModifiers::CONTROL;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.hotkey_vk = abort_vk;
        let reject = draft
            .apply_with_abort_chord(&mut cmd, abort_vk, HotkeyModifiers::CONTROL)
            .unwrap_err();
        assert!(matches!(reject, DialogReject::Message(_)), "{reject:?}");
        assert_eq!(cmd.key, 65);

        // Same vk with different modifiers is a different chord —
        // Win included: Win+Q resume next to Ctrl+Q abort saves,
        // and the Win bit persists on the command.
        draft.hotkey_mods = (HotkeyModifiers::CONTROL | HotkeyModifiers::WIN).0;
        draft
            .apply_with_abort_chord(&mut cmd, abort_vk, HotkeyModifiers::CONTROL)
            .unwrap();
        assert_eq!(
            cmd.modifiers,
            HotkeyModifiers::CONTROL | HotkeyModifiers::WIN
        );
        draft.hotkey_mods = HotkeyModifiers::ALT.0;
        draft
            .apply_with_abort_chord(&mut cmd, abort_vk, HotkeyModifiers::CONTROL)
            .unwrap();
        assert_eq!(cmd.key, abort_vk);

        // A stored command that already carries the conflicting
        // chord (loaded macro) must not wedge the dialog: an
        // unrelated edit (timeout) still saves, chord preserved.
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = abort_vk;
        cmd.modifiers = HotkeyModifiers::CONTROL;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.timeout_text = "5000".to_string();
        draft
            .apply_with_abort_chord(&mut cmd, abort_vk, HotkeyModifiers::CONTROL)
            .unwrap();
        assert_eq!(cmd.key, abort_vk);
        assert_eq!(cmd.pause_in_milliseconds, 5000);

        // Enabling hotkey mode on a stored abort chord is the
        // user arming the conflict — reject.
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = true;
        cmd.key = abort_vk;
        cmd.modifiers = HotkeyModifiers::CONTROL;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.wait_index = 1;
        assert!(draft
            .apply_with_abort_chord(&mut cmd, abort_vk, HotkeyModifiers::CONTROL)
            .is_err());
        assert!(cmd.wait_for_anything);

        // Alias spellings of the abort key conflict like the exact
        // spelling: Print (0x2A) and Snapshot (0x2C) grab the same
        // physical key, so moving the resume chord onto Print next
        // to a Snapshot abort chord rejects.
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = 65;
        cmd.modifiers = HotkeyModifiers::CONTROL;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.hotkey_vk = 0x2A;
        assert!(draft
            .apply_with_abort_chord(&mut cmd, 0x2C, HotkeyModifiers::CONTROL)
            .is_err());
        assert_eq!(cmd.key, 65);
        // Right-hand variants are distinct keys, not aliases.
        draft.hotkey_vk = 0xA1; // right Shift
        draft
            .apply_with_abort_chord(&mut cmd, 0xA0, HotkeyModifiers::CONTROL)
            .unwrap();

        // A stored alias conflict left effectively untouched saves,
        // including respelling it to the abort chord's own
        // spelling: the armed chord is the one already stored.
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = 0x2A;
        cmd.modifiers = HotkeyModifiers::CONTROL;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        draft.timeout_text = "7000".to_string();
        draft
            .apply_with_abort_chord(&mut cmd, 0x2C, HotkeyModifiers::CONTROL)
            .unwrap();
        draft.hotkey_vk = 0x2C;
        draft
            .apply_with_abort_chord(&mut cmd, 0x2C, HotkeyModifiers::CONTROL)
            .unwrap();
        assert_eq!(cmd.key, 0x2C);

        // Staying in any-activity mode never arms the chord.
        draft.wait_index = 0;
        draft
            .apply_with_abort_chord(&mut cmd, abort_vk, HotkeyModifiers::CONTROL)
            .unwrap();
    }

    // ----- non-editable -----

    #[test]
    fn wait_for_cursor_has_no_dialog_fields() {
        let cmd = openrecorder_engine::commands_wait::WaitForCursorCommand::new();
        assert!(cmd.edit_dialog_fields().is_none());
        assert!(MouseDraft::load(&cmd).is_none());
        assert!(KeyboardDraft::load(&cmd).is_none());
        assert!(DelayDraft::load(&cmd).is_none());
        assert!(WaitForWindowDraft::load(&cmd).is_none());
        assert!(WaitForUserDraft::load(&cmd).is_none());
        assert!(WaitForProcessDraft::load(&cmd).is_none());
    }

    #[test]
    fn key_names_table_matches_slint() {
        assert_eq!(KEY_NAMES.len(), 112);
        assert_eq!(KEY_NAMES[0], "key by keycode...");
        assert_eq!(KEY_NAMES[111], "Scroll");
        assert_eq!(MOUSE_EVENT_NAMES.len(), 11);
        assert_eq!(MOUSE_EVENT_NAMES[10], "HorizontalWheel");
    }

    #[test]
    fn headless_host_process_names_is_empty() {
        // Unsupported backends return an empty list (the specified would list
        // real processes; the Windows backend fills this in). Linux is the
        // exception: the headless host deliberately scans /proc there, so
        // IF PROCESS EXISTS / WAIT FOR PROCESS work without a display.
        let host = HeadlessHost::new();
        #[cfg(target_os = "linux")]
        assert!(!host.process_names().is_empty());
        #[cfg(not(target_os = "linux"))]
        assert!(host.process_names().is_empty());
        assert!(host.window_titles().is_empty());
    }

    // ----- T4 (audit w4 §4.4 / w3-edit-flow-e2e F1): out-of-range stored
    // numerics ---------------------------------------------------------
    //
    // `*Form_Load` assigns stored values to `NumericUpDown.Value`
    // UNGUARDED: an out-of-range `.mcr` value throws
    // `ArgumentOutOfRangeException` and the dialog fails to open. The
    // The delay and keyboard drafts now mirror the open-failure (with
    // an explanatory message instead of a silent no-op); the mouse
    // draft `clamp()`s on load for display but preserves the stored
    // value on OK while the field is untouched (audit w4 T4).

    #[test]
    fn mouse_out_of_range_stored_values_clamp_on_load_and_survive_ok() {
        // EditMouseForm_Load: textX/textY.Value = MouseX/MouseY
        // (widened ±100000, so 20000 survives), txWheelDelta (±1000),
        // numRandomize.Value = RandomizeCoordinatesBy (default 0..=100)
        // — wheel/randomize display clamped, but the untouched fields
        // must not rewrite the stored values on OK.
        let mut cmd = MouseCommand {
            mouse_x: 20_000,
            mouse_y: -20_000,
            wheel_delta: 5_000,
            randomize_coordinates_by: 250,
            ..Default::default()
        };
        let mut draft = MouseDraft::load(&cmd).unwrap();
        assert_eq!(draft.x_text, "20000");
        assert_eq!(draft.y_text, "-20000");
        assert_eq!(draft.wheel_delta_text, "1000");
        assert_eq!(draft.randomize_text, "100");
        // WheelDelta saves for wheel events.
        draft.event_text = "Wheel".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.mouse_x, 20_000);
        assert_eq!(cmd.mouse_y, -20_000);
        assert_eq!(cmd.wheel_delta, 5_000);
        assert_eq!(cmd.randomize_coordinates_by, 250);
    }

    #[test]
    fn keyboard_keycode_out_of_range_refuses_to_open() {
        // A stored `KeyCode5000` / `KeyCode-5` loads from the macro
        // file and plays back verbatim, but the keycode field only
        // spans 0..=1000. Clamping on load let a plain OK silently
        // rewrite it to 1000 / 0 — a different key than the one
        // stored. The editor refuses instead, like the delay editor,
        // and the command is left untouched. The boundary codes
        // themselves stay editable.
        for stored in [5_000, 1_001, -5, -1] {
            let cmd = KeyboardCommand {
                key_code: stored,
                ..Default::default()
            };
            assert!(KeyboardDraft::load(&cmd).is_none(), "KeyCode{stored}");
            let message = keyboard_editor_refusal(&cmd).unwrap();
            assert!(message.contains(&stored.to_string()), "{message}");
            assert!(message.contains("1000"), "{message}");
        }
        for stored in [0, 1_000] {
            let cmd = KeyboardCommand {
                key_code: stored,
                ..Default::default()
            };
            assert!(keyboard_editor_refusal(&cmd).is_none(), "KeyCode{stored}");
        }
        let cmd = KeyboardCommand {
            key_code: 1_000,
            ..Default::default()
        };
        let draft = KeyboardDraft::load(&cmd).unwrap();
        assert_eq!(draft.key_index, 0);
        assert_eq!(draft.keycode_text, "1000");
    }

    #[test]
    fn keyboard_editor_refusal_explains_unopenable_rows() {
        // Opening an out-of-range row must say why, name the stored
        // code and the editable range, report Cancelled exactly once,
        // and leave the command untouched. A non-KEYBOARD command
        // routed here by mistake stays a silent cancel.
        let open = |cmd: SharedCommand| {
            let notes: Rc<RefCell<Vec<String>>> = Rc::default();
            let notes2 = notes.clone();
            let hooks = EditDialogHooks {
                notify: Some(Rc::new(move |req| notes2.borrow_mut().push(req.text))),
                ..Default::default()
            };
            let outcomes: Rc<RefCell<Vec<DialogOutcome>>> = Rc::default();
            let outcomes2 = outcomes.clone();
            open_edit_keyboard(cmd, hooks, move |outcome| {
                outcomes2.borrow_mut().push(outcome);
            })
            .unwrap();
            (notes.take(), outcomes.take())
        };

        for stored in [5_000, -5] {
            let cmd: SharedCommand = Arc::new(std::sync::Mutex::new(KeyboardCommand {
                key_code: stored,
                ..Default::default()
            }));
            let before = cmd.lock().unwrap().to_line();
            let (notes, outcomes) = open(cmd.clone());
            assert_eq!(outcomes, vec![DialogOutcome::Cancelled], "{before}");
            assert_eq!(notes.len(), 1, "{before}: {notes:?}");
            assert!(
                notes[0].contains(&stored.to_string()),
                "{before}: {}",
                notes[0]
            );
            assert!(notes[0].contains("1000"), "{before}: {}", notes[0]);
            assert_eq!(cmd.lock().unwrap().to_line(), before, "unchanged");
        }

        let delay: SharedCommand = Arc::new(std::sync::Mutex::new(DelayCommand {
            pause_in_milliseconds: 1_000,
            randomize: false,
            randomize_milliseconds: 0,
        }));
        let (notes, outcomes) = open(delay);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(outcomes, vec![DialogOutcome::Cancelled]);
    }

    #[test]
    fn delay_out_of_range_stored_values_fail_to_open() {
        // C# EditDelayForm_Load has no try/catch: tbMilliseconds.Value =
        // PauseInMilliseconds (0..=1e9) throws for i32::MAX;
        // tbRandomizeMS.Value = RandomizeMilliseconds (0..=1e8) throws
        // when Randomize is checked — either way the dialog fails to
        // open. Mirrored: load returns None.
        let cases = [
            // ms out of range (tbMilliseconds.Value throws first).
            DelayCommand {
                pause_in_milliseconds: i32::MAX,
                randomize: false,
                randomize_milliseconds: 0,
            },
            DelayCommand {
                pause_in_milliseconds: -1,
                randomize: false,
                randomize_milliseconds: 0,
            },
            // ms in range but RandomizeMS out of range.
            DelayCommand {
                pause_in_milliseconds: 1_000,
                randomize: true,
                randomize_milliseconds: 200_000_000,
            },
            // RandomizeMS out of range is IGNORED when unchecked (C# only
            // assigns tbRandomizeMS.Value under `if (Randomize)`).
        ];
        for cmd in &cases[..3] {
            assert!(DelayDraft::load(cmd).is_none());
        }
        let unchecked = DelayCommand {
            pause_in_milliseconds: 1_000,
            randomize: false,
            randomize_milliseconds: 200_000_000,
        };
        assert!(DelayDraft::load(&unchecked).is_some());
    }

    #[test]
    fn delay_over_100_hours_fails_to_open() {
        // 400000000 ms = 111h6m40s: in C# GetHHMMSSStringFromMilliseconds
        // assigns tbHH.Value = 111 > Maximum 100 -> throws -> the dialog
        // FAILS TO OPEN. Mirrored: load returns None for any ms whose
        // hour component exceeds 100 (ms >= 363_600_000); the boundary
        // 363_599_999 ms = 100h59m59s still opens with hh "100".
        let cmd = DelayCommand {
            pause_in_milliseconds: 400_000_000,
            randomize: false,
            randomize_milliseconds: 0,
        };
        assert!(DelayDraft::load(&cmd).is_none());
        let boundary = DelayCommand {
            pause_in_milliseconds: 363_600_000,
            randomize: false,
            randomize_milliseconds: 0,
        };
        assert!(DelayDraft::load(&boundary).is_none());
        let ok = DelayCommand {
            pause_in_milliseconds: 363_599_999,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let draft = DelayDraft::load(&ok).unwrap();
        assert_eq!(draft.ms_text, "363599999");
        assert_eq!(draft.hh_text, "100");
        assert_eq!(draft.mm_text, "59");
        assert_eq!(draft.ss_text, "59");
        assert_eq!(draft.mss_text, "999");
    }

    #[test]
    fn delay_apply_rejects_value_dialog_cannot_reopen() {
        // The milliseconds field accepts up to 1e9 and HH=100/MM=60 are
        // both in-range, yet any total >= 363_600_000 (101 h) makes
        // `DelayDraft::load` refuse the command — saving it would trap
        // the row un-editable (double-click silently does nothing).
        // OK must reject it and leave the command untouched; the
        // boundary 363_599_999 still saves and reopens.
        let mut cmd = DelayCommand {
            pause_in_milliseconds: 1_000,
            randomize: false,
            randomize_milliseconds: 0,
        };
        let mut draft = DelayDraft::load(&cmd).unwrap();
        draft.ms_text = "363600000".to_string();
        draft.hh_text = "100".to_string();
        draft.mm_text = "60".to_string();
        draft.ss_text = "0".to_string();
        draft.mss_text = "0".to_string();
        assert!(draft.apply(&mut cmd).is_err());
        assert_eq!(cmd.pause_in_milliseconds, 1_000);

        draft.ms_text = "500000000".to_string();
        draft.mm_text = "0".to_string();
        assert!(draft.apply(&mut cmd).is_err());
        assert_eq!(cmd.pause_in_milliseconds, 1_000);

        draft.ms_text = "363599999".to_string();
        draft.hh_text = "100".to_string();
        draft.mm_text = "59".to_string();
        draft.ss_text = "59".to_string();
        draft.mss_text = "999".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 363_599_999);
        assert!(DelayDraft::load(&cmd).is_some());
    }

    #[test]
    fn delay_editor_refusal_explains_unopenable_rows() {
        // A stored DELAY the editor cannot show (hand-edited file:
        // negative, over 100 hours, or a checked randomize amount over
        // its maximum) used to make double-click silently do nothing.
        // The opener must say why, name the stored value and the
        // editable range, report Cancelled exactly once, and leave
        // the command untouched. A non-DELAY command routed here by
        // mistake stays a silent cancel.
        let open = |cmd: SharedCommand| {
            let notes: Rc<RefCell<Vec<String>>> = Rc::default();
            let notes2 = notes.clone();
            let hooks = EditDialogHooks {
                notify: Some(Rc::new(move |req| notes2.borrow_mut().push(req.text))),
                ..Default::default()
            };
            let outcomes: Rc<RefCell<Vec<DialogOutcome>>> = Rc::default();
            let outcomes2 = outcomes.clone();
            open_edit_delay(cmd, hooks, move |outcome| {
                outcomes2.borrow_mut().push(outcome);
            })
            .unwrap();
            (notes.take(), outcomes.take())
        };
        let shared_delay = |ms: i32, randomize: bool, rand_ms: i32| -> SharedCommand {
            Arc::new(std::sync::Mutex::new(DelayCommand {
                pause_in_milliseconds: ms,
                randomize,
                randomize_milliseconds: rand_ms,
            }))
        };

        for (cmd, stored) in [
            (shared_delay(500_000_000, false, 0), "500000000"),
            (shared_delay(-50, false, 0), "-50"),
            (shared_delay(1_000, true, 200_000_000), "200000000"),
            (shared_delay(1_000, true, -5), "-5"),
        ] {
            let before = cmd.lock().unwrap().to_line();
            let (notes, outcomes) = open(cmd.clone());
            assert_eq!(outcomes, vec![DialogOutcome::Cancelled], "{before}");
            assert_eq!(notes.len(), 1, "{before}: {notes:?}");
            assert!(notes[0].contains(stored), "{before}: {}", notes[0]);
            assert!(
                notes[0].contains("363599999") && notes[0].contains("100000000"),
                "{before}: {}",
                notes[0]
            );
            assert_eq!(cmd.lock().unwrap().to_line(), before, "unchanged");
        }

        // The bulk-edit remedy is only offered when it can actually
        // make the row editable: it rewrites the base delay but never
        // the randomize amount.
        let (notes, _) = open(shared_delay(500_000_000, false, 0));
        assert!(notes[0].contains("Bulk edit delays"), "{}", notes[0]);
        let (notes, _) = open(shared_delay(1_000, true, 200_000_000));
        assert!(!notes[0].contains("Bulk edit delays"), "{}", notes[0]);
        assert!(notes[0].contains("edit the macro file"), "{}", notes[0]);

        // Wrong command type: silent cancel, no message.
        let keyboard: SharedCommand = Arc::new(std::sync::Mutex::new(KeyboardCommand {
            key_code: 65,
            ..Default::default()
        }));
        let (notes, outcomes) = open(keyboard);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(outcomes, vec![DialogOutcome::Cancelled]);
    }

    #[test]
    fn wait_out_of_range_timeout_survives_untouched_ok() {
        // The loader accepts timeouts far past the field bound
        // (0..=1000000) and playback honours them, but load shows
        // the value clamped — an untouched OK (or one editing only
        // another field) must not silently rewrite the stored
        // timeout to the bound. Editing the timeout text opts back
        // into the usual parse-and-clamp.
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "x".to_string();
        cmd.pause_in_milliseconds = 5_000_000;
        let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
        assert_eq!(draft.timeout_text, "1000000");
        draft.treat_as_regex = true;
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 5_000_000);
        assert!(cmd.treat_as_regex);
        draft.timeout_text = "99999999".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 1_000_000);

        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "proc".to_string();
        cmd.pause_in_milliseconds = 2_147_483_647;
        let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
        assert_eq!(draft.timeout_text, "1000000");
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 2_147_483_647);
        draft.timeout_text = "250".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 250);

        let mut cmd = WaitForUserCommand::new();
        cmd.pause_in_milliseconds = 5_000_000;
        let mut draft = WaitForUserDraft::load(&cmd).unwrap();
        assert_eq!(draft.timeout_text, "1000000");
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 5_000_000);
        draft.timeout_text = "0".to_string();
        draft.apply(&mut cmd).unwrap();
        assert_eq!(cmd.pause_in_milliseconds, 0);
    }

    #[test]
    fn wait_timeout_negative_or_fraction_rejects_instead_of_waiting_forever() {
        // A timeout of 0 is the deliberate wait-forever value in
        // all three WAIT dialogs, so a typed negative (clamped to
        // 0) or a fraction in (0, 1) (truncated to 0) must reject
        // like garbage instead of silently storing an unbounded
        // wait. An explicit 0 still means wait forever, a
        // fraction at or above 1 still truncates, and over-max
        // still clamps.
        for bad in ["-5", "-1", "0.5", "-0.5", ""] {
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = "x".to_string();
            cmd.pause_in_milliseconds = 5000;
            let mut draft = WaitForWindowDraft::load(&cmd).unwrap();
            draft.timeout_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Wait timeout")),
                "window timeout {bad:?} must reject"
            );
            assert_eq!(cmd.pause_in_milliseconds, 5000);

            let mut cmd = WaitForProcessCommand::new();
            cmd.process_name = "proc".to_string();
            cmd.pause_in_milliseconds = 5000;
            let mut draft = WaitForProcessDraft::load(&cmd).unwrap();
            draft.timeout_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Wait timeout")),
                "process timeout {bad:?} must reject"
            );
            assert_eq!(cmd.pause_in_milliseconds, 5000);

            let mut cmd = WaitForUserCommand::new();
            cmd.pause_in_milliseconds = 5000;
            let mut draft = WaitForUserDraft::load(&cmd).unwrap();
            draft.timeout_text = bad.to_string();
            assert_eq!(
                draft.apply(&mut cmd),
                Err(DialogReject::InvalidNumber("Wait timeout")),
                "user timeout {bad:?} must reject"
            );
            assert_eq!(cmd.pause_in_milliseconds, 5000);
        }

        // Explicit values keep their established meanings.
        assert_eq!(resolve_wait_timeout("0", 5000), Ok(0));
        assert_eq!(resolve_wait_timeout("0.0", 5000), Ok(0));
        assert_eq!(resolve_wait_timeout("250.9", 5000), Ok(250));
        assert_eq!(resolve_wait_timeout("99999999", 5000), Ok(1_000_000));
        // An untouched out-of-range stored timeout still survives
        // via its clamped display text, negative included.
        assert_eq!(resolve_wait_timeout("0", -5000), Ok(-5000));
        assert_eq!(resolve_wait_timeout("1000000", 5_000_000), Ok(5_000_000));
    }

    #[test]
    fn finished_session_blocks_queued_callbacks_but_reject_stays_live() {
        // The guard every OK/aux callback checks first: live until
        // the first close claims the session, finished ever after —
        // so a queued OK after Cancel cannot re-apply the draft and
        // a queued second OK cannot re-commit. A validation reject
        // never claims the session (the OK handler only calls
        // `finish_dialog` on `Ok`), so retrying stays possible.
        let session = Rc::new(RefCell::new(DialogSession {
            finished: false,
            on_closed: Some(Box::new(|_| {})),
        }));
        assert!(!session_finished(&session));
        // Simulated rejected OK: no finish, still live for retry.
        assert!(!session_finished(&session));
        session.borrow_mut().finished = true;
        assert!(session_finished(&session));
        assert!(session_finished(&session));
    }

    /// Source pin (the callbacks need a live window): all six
    /// batch-1 OK handlers check `session_finished` before
    /// `mark_dirty`/draft apply, and the auxiliary callbacks with
    /// effects outside the form (capture, F3 hide, help, refresh)
    /// check it too. Cancel/native-X need no extra guard — their
    /// only effect is `finish_dialog`, which is already single-shot.
    #[test]
    fn batch1_close_paths_are_single_shot() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialogs_edit1.rs"),
        )
        .unwrap();
        // 6 OK + capture + hide + help + 2 refresh = 11 guarded sites
        // (plus this test's own match string).
        assert!(
            src.matches("if session_finished(&session) {").count() >= 12,
            "every batch-1 OK/aux callback must guard on session_finished"
        );
        // Each OK guard precedes its mark_dirty call.
        for chunk in src.split("form.on_ok_pressed").skip(1).take(6) {
            let guard = chunk.find("session_finished").expect("OK guard");
            let dirty = chunk.find("mark_dirty").expect("OK mark_dirty");
            assert!(guard < dirty, "OK guard must run before mark_dirty/apply");
        }
    }

    /// Deactivation mid-hold on a NumericUpDown spinner half
    /// must end the accelerating hold-to-repeat: no pointer
    /// cancel is synthesized on deactivation and the button-up
    /// lands in the other app, so the value kept stepping
    /// (faster and faster) while the dialog was inactive.
    #[test]
    fn spinner_hold_repeat_stops_on_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            spinner_hold_repeat_stops_on_deactivation_body,
        );
    }

    fn spinner_hold_repeat_stops_on_deactivation_body() {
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
        let form = EditDelayForm::new().unwrap();
        form.set_poll_active(false);
        form.set_ms_text("1000".into());
        form.show().unwrap();
        wait(100);
        // Milliseconds spinner up-half: field at client
        // (185,61) 120 wide, caption 32 — spinner column x
        // 286..304, up half y 93..103.
        let up = slint::LogicalPosition::new(295.0, 98.0);
        let press = |form: &EditDelayForm| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: up,
                button: PointerEventButton::Left,
            });
        };
        let release = |form: &EditDelayForm| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: up,
                button: PointerEventButton::Left,
            });
        };
        press(&form);
        wait(60);
        assert_eq!(form.get_ms_text().as_str(), "1001", "press steps once");
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        // Well past the 500ms first repeat + accelerating ticks.
        wait(1000);
        assert_eq!(
            form.get_ms_text().as_str(),
            "1001",
            "spinner repeat must stop on deactivation"
        );
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(600);
        assert_eq!(
            form.get_ms_text().as_str(),
            "1001",
            "spinner repeat must not resume after reactivation"
        );
        release(&form);
        wait(60);
        // A fresh hold still repeats, and releasing stops it.
        press(&form);
        wait(1200);
        let held: i64 = form.get_ms_text().parse().unwrap();
        assert!(held > 1003, "fresh hold must repeat, ms={held}");
        release(&form);
        wait(600);
        assert_eq!(form.get_ms_text().parse::<i64>().unwrap(), held);
        form.hide().unwrap();
    }

    /// Disabling a NumericUpDown mid-hold must end the
    /// hold-to-repeat latch: the spinner halves' TouchAreas are
    /// `enabled: root.enabled`, so a pointer-up delivered while
    /// disabled is swallowed, and the repeat timer is gated on
    /// `enabled` — without clearing the latch, re-enabling the
    /// control (here the Randomize checkbox toggling the
    /// random-ms spinner) resumes stepping with no button held.
    #[test]
    fn spinner_hold_repeat_stops_on_disable() {
        crate::ui_test_harness::run_on_ui_thread(
            spinner_hold_repeat_stops_on_disable_body,
        );
    }

    fn spinner_hold_repeat_stops_on_disable_body() {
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
        let form = EditDelayForm::new().unwrap();
        form.set_poll_active(false);
        form.set_randomize(true);
        form.set_randomize_ms_text("100".into());
        form.show().unwrap();
        wait(100);
        // Random-ms spinner up-half: field at client (334,277)
        // 110 wide, caption 32 — spinner column x 425..443,
        // up half y 309..319.
        let up = slint::LogicalPosition::new(434.0, 314.0);
        let press = |form: &EditDelayForm| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: up,
                button: PointerEventButton::Left,
            });
        };
        let release = |form: &EditDelayForm| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: up,
                button: PointerEventButton::Left,
            });
        };
        press(&form);
        wait(60);
        assert_eq!(
            form.get_randomize_ms_text().as_str(),
            "101",
            "press steps once"
        );
        // Disable mid-hold, release while disabled (the up is
        // swallowed by the disabled TouchArea), then re-enable:
        // the repeat must not resume on its own.
        form.set_randomize(false);
        wait(60);
        release(&form);
        wait(60);
        form.set_randomize(true);
        wait(1200);
        assert_eq!(
            form.get_randomize_ms_text().as_str(),
            "101",
            "spinner repeat must not resume after disable/release/re-enable"
        );
        // A fresh hold still repeats, and releasing stops it.
        press(&form);
        wait(1200);
        let held: i64 = form.get_randomize_ms_text().parse().unwrap();
        assert!(held > 103, "fresh hold must repeat, ms={held}");
        release(&form);
        wait(600);
        assert_eq!(form.get_randomize_ms_text().parse::<i64>().unwrap(), held);
        form.hide().unwrap();
    }
    /// Hiding the dialog mid-hold on a spinner half (Esc/OK
    /// with the other hand) must end the hold-to-repeat:
    /// the button-up lands outside the hidden window, so
    /// without clearing the latch the accelerating repeat
    /// kept stepping while hidden and after re-show.
    #[test]
    fn spinner_hold_repeat_stops_on_dialog_hide() {
        crate::ui_test_harness::run_on_ui_thread(
            spinner_hold_repeat_stops_on_dialog_hide_body,
        );
    }

    fn spinner_hold_repeat_stops_on_dialog_hide_body() {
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
        let form = EditDelayForm::new().unwrap();
        form.set_poll_active(false);
        form.set_ms_text("1000".into());
        form.show().unwrap();
        wait(100);
        // Milliseconds spinner up-half (see the deactivation
        // test above for the geometry).
        let up = slint::LogicalPosition::new(295.0, 98.0);
        let press = |form: &EditDelayForm| {
            form.window().dispatch_event(WindowEvent::PointerPressed {
                position: up,
                button: PointerEventButton::Left,
            });
        };
        let release = |form: &EditDelayForm| {
            form.window().dispatch_event(WindowEvent::PointerReleased {
                position: up,
                button: PointerEventButton::Left,
            });
        };
        press(&form);
        wait(60);
        assert_eq!(form.get_ms_text().as_str(), "1001", "press steps once");
        form.hide().unwrap();
        // Hiding a focused window deactivates it (the OS
        // event the harness must dispatch explicitly, as in
        // the deactivation test above).
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        // Well past the 500ms first repeat + accelerating ticks.
        wait(1000);
        assert_eq!(
            form.get_ms_text().as_str(),
            "1001",
            "spinner repeat must stop while dialog hidden"
        );
        form.show().unwrap();
        form.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(600);
        assert_eq!(
            form.get_ms_text().as_str(),
            "1001",
            "spinner repeat must not resume after dialog re-show"
        );
        release(&form);
        wait(60);
        // A fresh hold still repeats, and releasing stops it.
        press(&form);
        wait(1200);
        let held: i64 = form.get_ms_text().parse().unwrap();
        assert!(held > 1003, "fresh hold must repeat, ms={held}");
        release(&form);
        wait(600);
        assert_eq!(form.get_ms_text().parse::<i64>().unwrap(), held);
        form.hide().unwrap();
    }

}
