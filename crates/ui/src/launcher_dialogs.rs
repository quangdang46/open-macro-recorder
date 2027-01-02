//! Glue for the launcher's `EditHotkeyForm` and `SettingsForm`
//! (`ui/dialogs/launcher_edit_hotkey.slint`,
//! `ui/dialogs/launcher_settings.slint`) — ports of
//! the specification / the specification + the specification from
//! the reference design `MacroLauncher.the desktop UI`.
//!
//! behaviour compatibility notes:
//! - `EditHotkeyForm.btnOK_Click`: `tbPath.Text.Trim() == "" ||
//!   !File.Exists(tbPath.Text)` -> `MessageBox.Show("Please enter a
//!   valid path.")`, `_preventClosing = true`, `_tbPath.Focus()` and the
//!   form stays open. NOTE `File.Exists` sees the UNtrimmed text — only
//!   the emptiness check trims (see [`macro_path_valid`]). On success the
//!   form writes `Macropath`/`KeyCode`/`Modifiers` back onto the
//!   `MacroHotkey`; `IsEnabled` is NOT touched by the dialog.
//! - The capture control shows and assigns all four modifiers
//!   (Alt/Ctrl/Shift/Win — every backend arms Win), so a stored Win
//!   chord loads, displays and commits intact; only stray bits
//!   outside the four defined flags are masked.
//! - `MacroHotkey.OpenForEditing` wraps the dialog in
//!   `UnregisterAllHotkeys`/`RegisterAllHotkeys`; [`commit_edit`] goes
//!   through [`LauncherRuntime::update_entry`], which re-arms only the
//!   edited chord — equivalent because no other entry changed.
//! - `btnBrowse_Click`: `OpenFileDialog.InitialDirectory =
//!   Path.GetDirectoryName(tbPath.Text)` when non-empty; filter
//!   `"Macro files|*.mcr"`, `DefaultExt = "*.mcr"`. The picker itself is
//!   host-side (`browse()` callback) — `rfd` is not a `ui` dependency.
//! - `SettingsForm` edits five values: `AutoStart` + `StartMinimized`
//!   (launcher-only) and `AbortPlayKey`/`AbortPlayKeyMod`/`HidePlayWnd`
//!   (shared engine `Settings`, delegated in C# too). Its OK also
//!   runs the main Settings dialog's abort-vs-Play/Pause duplicate
//!   check ([`validate_settings_draft`]): this dialog is the other
//!   place the abort chord can be set, and the engine arms it
//!   alongside the stored `PausePlayKey`.
//!
//! internal notes:
//! - `Settings.AutoStart` writes `HKCU\...\CurrentVersion\Run`
//!   ("OpenMacroRecorder Hotkey Launcher") in C#. The flag persists in
//!   `<config>/OpenMacroRecorder/launcher_settings.json`
//!   ([`LauncherSettingsStore`]); actual registration at login is
//!   implemented platform-side — `apply_auto_start_platform`
//!   (registry Run key on Windows, launchd agent on macOS, XDG
//!   autostart `.desktop` entry on Linux; no-op on other platforms),
//!   probed via
//!   `auto_start_probe` so the checkbox reflects real state.
//! - `AbortPlayKey`/`AbortPlayKeyMod`/`HidePlayWnd` persist through
//!   `settings_store` (`settings.json`) and are pushed into the live
//!   engine via [`LauncherRuntime::apply_engine_settings`] on commit.
//!   `StartMinimized` is likewise runtime-backed via
//!   [`LauncherRuntime::set_start_minimized`].

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use openrecorder_engine::primitives::{canonical_hotkey_vk, HotkeyModifiers};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store::{self, config_dir};

use crate::dialogs_edit1::path_field_text;
use crate::launcher::{
    entry_path_has_nul, heal_trailing_separator_path, main_hotkey_conflict, probe_paths_bounded,
    sanitize_entry_path, sanitize_hotkey_vk, HotkeyEntry, LauncherStore,
};
use crate::launcher_runtime::LauncherRuntime;
use crate::{LauncherEditHotkeyForm, LauncherSettingsForm};

// ---------------- EditHotkeyForm ------------------------------------------

/// Verbatim `MessageBox.Show` text from `EditHotkeyForm.btnOK_Click`.
pub const INVALID_PATH_MESSAGE: &str = "Please enter a valid path.";

/// `OpenFileDialog.FileName = "openFileDialog1"` — a bogus designer
/// artifact in C# that pre-fills that literal name in the picker;
/// replicated verbatim (`DefaultExt="*.mcr"` is a no-op on open dialogs).
pub const MACRO_FILE_DEFAULT_EXT: &str = "openFileDialog1";

/// The three fields `EditHotkeyForm` edits, as plain Rust state. Mirrors
/// the form's `path-text` / `hotkey-vk` / `hotkey-mods` properties so the
/// logic is testable without a Slint runtime.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HotkeyDraft {
    /// `tbPath.Text` — the `.mcr` path text (may be relative). For a
    /// non-UTF-8 entry/pick this is the lossy display spelling; the
    /// verbatim path rides in [`HotkeyDraft::verbatim_path`].
    pub path: String,
    /// The verbatim path behind `path` when the text cannot hold it:
    /// seeded from an entry whose name is non-UTF-8, carries a
    /// CR/LF the single-line field destroys on load, or would be
    /// paste-healed into a different spelling (see
    /// [`verbatim_seed_path`]), and from the browse picker's chosen
    /// file. Honoured only while `path` still shows its display
    /// spelling — once the user edits the text, the typed spelling
    /// wins and this is ignored.
    pub verbatim_path: Option<PathBuf>,
    /// The field text as first displayed for `verbatim_path`
    /// (the entry's display spelling, or the text read back
    /// after a Browse pick). The verbatim path is honoured only
    /// while the field still shows this spelling (modulo the
    /// single-line field's LF-to-space mangle): an edit TO a
    /// spelling that merely normalises alike — removing the
    /// trailing space / quote pair / CR the stored spelling
    /// carries — is a deliberate edit to the healed namesake,
    /// and judging untouched by normalised spellings alone
    /// validated (and wedged OK on, or silently committed) the
    /// verbatim file instead of the one now shown. `None` when
    /// no display was captured (draft built by hand); the
    /// normalised check alone then decides, as before.
    pub verbatim_display: Option<String>,
    /// `hotkeyControl1.Hotkey` — Windows VK code, 0 = "None".
    pub vk: i32,
    /// Modifier flags — Alt=1 Ctrl=2 Shift=4 Win=8.
    pub modifier: i32,
}

/// The four defined modifier bits (Alt|Ctrl|Shift|Win). The capture
/// control represents all of them; stray stored bits are masked so
/// display, commit and registration agree on the armed chord.
const LAUNCHER_MOD_MASK: i32 = 0x0F;

/// The verbatim path to seed behind an entry's display text, when
/// the single-line path field cannot hold the name as-is: non-UTF-8
/// (the field shows the lossy spelling), a CR/LF in the name
/// (legal on Unix, arrives via file drop or the store; the field
/// turns LF into a space and the commit normalisation drops CR,
/// so an untouched hotkey-only edit validated — and on failed OK
/// stored — a mangled spelling naming no file), or a spelling the
/// commit's paste healing would rewrite (surrounding whitespace —
/// a macro file really named `a.mcr ` — or a quote pair wrapping
/// the whole stored path). The healing only spares a literal
/// spelling while that file exists, so an untouched edit of a
/// temporarily missing padded entry validated against its trimmed
/// namesake instead — committing onto that different macro when
/// it existed, and on failed OK overwriting the stored spelling
/// with the trimmed one even when the dialog was then cancelled.
/// Ordinary names seed nothing: their typed spelling, paste
/// artefacts included, keeps the `path_field_text` healing.
pub fn verbatim_seed_path(entry: &HotkeyEntry) -> Option<PathBuf> {
    if entry_path_has_nul(&entry.path) {
        // Never seed the garbage spelling behind the field: it
        // names no file on any filesystem (see
        // `sanitize_entry_path`); the draft seeds empty instead.
        return None;
    }
    let display = entry.path_display();
    (entry.path.to_str().is_none()
        || display.contains(['\r', '\n'])
        || matches!(
            openrecorder_engine::unquote_pasted_path(&display),
            std::borrow::Cow::Owned(_)
        ))
    .then(|| entry.path.clone())
}

impl HotkeyDraft {
    /// `EditHotkeyForm_Load`: seed the form from a `MacroHotkey`,
    /// Win bit included.
    pub fn from_entry(entry: &HotkeyEntry) -> Self {
        Self {
            // A NUL-bearing stored path seeds empty, not its
            // invisible-NUL display spelling: load already heals
            // it — this covers entries constructed in memory, so
            // the field never shows (or commits back) a path that
            // can never name a file.
            path: if entry_path_has_nul(&entry.path) {
                String::new()
            } else {
                entry.path_display()
            },
            verbatim_display: verbatim_seed_path(entry)
                .as_ref()
                .map(|_| entry.path_display()),
            verbatim_path: verbatim_seed_path(entry),
            // A garbage VK displayed as "None"/"?" yet committed
            // back verbatim; seed it unbound so display and commit
            // agree (load already sanitizes — this covers entries
            // constructed in memory).
            vk: sanitize_hotkey_vk(entry.vk),
            modifier: entry.modifier & LAUNCHER_MOD_MASK,
        }
    }

    /// Read the current form field values (call on `ok()`).
    pub fn from_form(form: &LauncherEditHotkeyForm) -> Self {
        Self {
            path: form.get_path_text().to_string(),
            verbatim_path: None,
            verbatim_display: None,
            vk: form.get_hotkey_vk(),
            modifier: form.get_hotkey_mods(),
        }
    }

    /// `EditHotkeyForm_Load` equivalent — push a draft into the form.
    pub fn apply_to_form(&self, form: &LauncherEditHotkeyForm) {
        form.set_path_text(self.path.as_str().into());
        form.set_hotkey_vk(self.vk);
        form.set_hotkey_mods(self.modifier);
    }

    /// `EditHotkeyForm_Load` for a whole entry.
    pub fn load_entry(entry: &HotkeyEntry, form: &LauncherEditHotkeyForm) {
        Self::from_entry(entry).apply_to_form(form);
    }

    /// The path this draft actually names: the verbatim entry/pick
    /// while the field still shows its display spelling, else the
    /// typed text with single-line-field normalisation (strip a
    /// pasted CR, stray surrounding spaces and a quoted "copy as
    /// path" spelling — see `path_field_text`; the verbatim quoted
    /// spelling always failed validation even when the macro file
    /// was right there). The untouched check compares NORMALISED
    /// spellings: the field itself may already have turned a
    /// name's LF into a space, and normalisation trims a leading
    /// space off a non-UTF-8 name's lossy spelling — comparing
    /// against the raw lossy text missed both and committed the
    /// mangled spelling. That normalised check alone cannot tell
    /// an edit TO the healed namesake spelling (trailing space /
    /// quotes / CR removed) from untouched, so when the display
    /// spelling was captured ([`HotkeyDraft::verbatim_display`])
    /// the field must still show it; only a spelling the field
    /// itself mangled on load (LF handed back as a space) is
    /// indistinguishable from untouched, and the verbatim file
    /// wins there.
    fn effective_path(&self) -> PathBuf {
        let text = path_field_text(&self.path);
        let display_untouched = match &self.verbatim_display {
            None => true,
            Some(display) => self.path == *display || self.path == display.replace('\n', " "),
        };
        let mut path = if let Some(verbatim) = &self.verbatim_path {
            if display_untouched && text == path_field_text(&verbatim.to_string_lossy()) {
                verbatim.clone()
            } else {
                PathBuf::from(text)
            }
        } else {
            PathBuf::from(text)
        };
        // A NUL in the typed/pasted text or the verbatim spelling
        // names no file on any filesystem: heal to empty so
        // commit rejects it as blank and the failed-OK mutation
        // never writes the garbage spelling onto the entry (the
        // store load/save heal the same way).
        sanitize_entry_path(&mut path);
        // A trailing-separator spelling of an existing macro file
        // (`a.mcr/`, `a.mcr/.` — typed, pasted, or loaded from
        // the store) stats as ENOTDIR, so OK rejected a file that
        // was right there. Heal to
        // the file it names, like the read-side path resolution
        // elsewhere; only when the healed spelling really is a
        // file, so a directory or missing name keeps its exact
        // spelling (and its invalid verdict).
        let healed = heal_trailing_separator_path(&path);
        if healed.as_os_str() != path.as_os_str() && healed.is_file() {
            path = healed;
        }
        path
    }

    /// `btnOK_Click` validation + write-back. Returns
    /// [`INVALID_PATH_MESSAGE`] (the verbatim MessageBox text) when the
    /// path is blank or the file does not exist — the caller keeps the
    /// dialog open and calls `form.focus_path()` like `_tbPath.Focus()`.
    /// On success writes `Macropath`/`KeyCode`/`Modifiers` onto `entry`
    /// (`IsEnabled` untouched, exactly like C#). A hand-typed relative
    /// path is stored absolutized against the cwd that just validated
    /// it: the entry is persisted and replayed by later processes whose
    /// cwd depends on how they were launched, so a stored relative
    /// spelling would silently fail the replay `File.Exists` gate (or
    /// resolve to a same-named file elsewhere). Already-absolute
    /// spellings keep their exact form.
    pub fn commit(&self, entry: &mut HotkeyEntry) -> Result<(), &'static str> {
        let path = self.effective_path();
        if !macro_path_valid_path(&path) {
            return Err(INVALID_PATH_MESSAGE);
        }
        entry.path = stored_macro_path(&path);
        entry.vk = sanitize_hotkey_vk(self.vk);
        entry.modifier = self.modifier & LAUNCHER_MOD_MASK;
        Ok(())
    }

    /// The C# failed-OK quirk: `btnOK_Click` assigns
    /// `Macropath`/`KeyCode`/`Modifiers` unconditionally — the
    /// `preventClosing` flag only cancels the *close*, the mutation
    /// already happened. No validation.
    pub fn apply_unchecked(&self, entry: &mut HotkeyEntry) {
        entry.path = self.effective_path();
        entry.vk = sanitize_hotkey_vk(self.vk);
        entry.modifier = self.modifier & LAUNCHER_MOD_MASK;
    }
}

/// Blank or not an existing file. Callers pass the
/// `path_field_text`-normalised spelling, so a quoted/padded paste
/// validates against the file it names.
pub fn macro_path_valid(path: &str) -> bool {
    macro_path_valid_path(Path::new(path))
}

/// [`macro_path_valid`] for a verbatim (possibly non-UTF-8) path:
/// blank (empty or whitespace-only spelling) or not an existing
/// file. The whitespace check goes through the lossy spelling —
/// a name made only of non-UTF-8 bytes is not blank.
///
/// Deliberately NOT bounded like the startup probes: this runs
/// once per explicit OK click on the single path the user just
/// typed/picked, and its whole job is the existence answer — a
/// timeout-as-invalid verdict would reject a macro on a merely
/// slow share with the "valid path" message.
fn macro_path_valid_path(path: &Path) -> bool {
    !path.to_string_lossy().trim().is_empty()
        && (path.is_file() || heal_trailing_separator_path(path).is_file())
}

/// Spelling persisted for a validated macro path: absolutize a
/// relative path lexically against the current cwd (no symlink
/// resolution, so the stored spelling stays the one the user typed,
/// pinned to this cwd — same approach as `edit_flow`'s
/// `absolutize_path` for `_strCurrentFile`). Absolute paths keep
/// their exact form; on absolutize failure the raw spelling is
/// kept. Verbatim throughout — a non-UTF-8 name or cwd no longer
/// forces the raw (cwd-dependent) spelling.
fn stored_macro_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The folder a path spelling asks the picker to start in: the
/// path itself when it names a folder (an existing directory, or a
/// trailing-separator spelling), else its parent. `None` for a
/// bare file name.
fn browse_seed_candidate(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        return Some(path.to_path_buf());
    }
    let spelling = path.to_string_lossy();
    if spelling.ends_with(['/', '\\']) && spelling.len() > 1 {
        return Some(path.to_path_buf());
    }
    path.parent()
        .map(Path::to_path_buf)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Resolve a seed candidate to a folder that really exists: the
/// candidate itself, else its nearest existing ancestor folder,
/// else `None` for the picker default. Seeding a native picker
/// with a nonexistent folder (a deleted/renamed macro folder, a
/// typed path under a plain file) can make Browse open nowhere at
/// all; the ancestor is where the file used to live. The
/// filesystem root is only seeded when it is the candidate itself
/// (a file directly in `/`), never as a walk-up fallback.
fn resolve_browse_seed(candidate: &Path) -> Option<PathBuf> {
    let mut current = Some(candidate);
    while let Some(dir) = current {
        if dir.is_dir() {
            if dir.parent().is_some() || dir == candidate {
                return Some(dir.to_path_buf());
            }
            return None;
        }
        current = dir.parent().filter(|p| !p.as_os_str().is_empty());
    }
    None
}

/// `btnBrowse_Click`: `OpenFileDialog.InitialDirectory =
/// Path.GetDirectoryName(tbPath.Text)` when the text is non-empty.
/// Returns the directory to seed the host's picker, or `None` for the
/// picker default (C# passes "" -> default location). Path separators
/// are platform-native, matching `File.Exists`/`Path::is_file`.
/// The seed is resolved to a folder that exists (see
/// [`resolve_browse_seed`]); a field naming a folder seeds that
/// folder itself.
pub fn browse_initial_dir(path: &str) -> Option<PathBuf> {
    // A literal spelling whose folder really exists wins as-is: a
    // leading-space folder name (`" macros/a.mcr"`, the file inside
    // since deleted) would otherwise be paste-trimmed into a
    // namesake folder. Only an exact existing folder qualifies, so
    // quoted/padded pastes still fall through to the healing below.
    if !path.contains(['\r', '\n']) {
        if let Some(candidate) = browse_seed_candidate(Path::new(path)) {
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    // Seed from the unquoted spelling: a quoted/padded paste would
    // otherwise seed the picker in a nonexistent quoted folder.
    let path = path_field_text(path);
    if path.is_empty() {
        return None;
    }
    browse_seed_candidate(Path::new(&path)).and_then(|c| resolve_browse_seed(&c))
}

/// [`browse_initial_dir`] for the edit dialog's field plus the
/// verbatim path behind it (entry seed or previous Browse pick).
/// While the field still shows that path's display spelling, seed
/// from its real parent: a CR/LF in a directory component is
/// destroyed by the single-line field (LF becomes a space, CR is
/// dropped by normalisation) and a padded non-UTF-8 spelling is
/// trimmed, so seeding from the field text alone opened the picker
/// in a mangled, usually nonexistent folder — on the first Browse
/// from such an entry and again on every Browse after picking a
/// file there. The untouched check compares NORMALISED spellings,
/// exactly like `HotkeyDraft::effective_path`, so the seed and the
/// commit agree on which file the field names; text edited to a
/// different file seeds from the typed spelling.
pub fn browse_initial_dir_for_field(text: &str, verbatim: Option<&Path>) -> Option<PathBuf> {
    if let Some(verbatim) = verbatim {
        if path_field_text(text) == path_field_text(&verbatim.to_string_lossy()) {
            // The verbatim folder (or its nearest existing ancestor
            // when it was deleted/renamed since) — never the
            // mangled field spelling's folder. A bare verbatim file
            // name has no folder to seed and falls through.
            if let Some(seed) =
                browse_seed_candidate(verbatim).and_then(|c| resolve_browse_seed(&c))
            {
                return Some(seed);
            }
        }
    }
    browse_initial_dir(text)
}

/// [`browse_initial_dir_for_field`] plus the field text as first
/// displayed when the dialog opened. The normalised untouched
/// check alone cannot tell an edit to a spelling that normalises
/// alike from the mangled display: a stored CR directory edited
/// to its CR-less namesake (or the reverse paste) normalises to
/// the stored text, so the verbatim folder captured at open won
/// over the folder the user had just typed. A field whose text
/// still equals its initial display — or that display with the
/// single-line field's LF-to-space mangle applied, when the
/// mangle lands after the capture — is untouched and keeps the
/// verbatim seed; any other text is an edit and seeds from the
/// typed spelling, a typed CR folder included (the field keeps
/// the CR, normalisation would drop it onto the namesake).
pub fn browse_initial_dir_for_field_display(
    text: &str,
    verbatim: Option<&Path>,
    initial_display: &str,
) -> Option<PathBuf> {
    if text == initial_display || text == initial_display.replace('\n', " ") {
        return browse_initial_dir_for_field(text, verbatim);
    }
    if text.contains('\r') {
        if let Some(seed) =
            browse_seed_candidate(Path::new(text)).and_then(|c| resolve_browse_seed(&c))
        {
            return Some(seed);
        }
    }
    browse_initial_dir(text)
}

/// Browse seeding state for the launcher edit dialog: the
/// verbatim path behind the field (entry seed or previous Browse
/// pick) paired with the field text as first displayed for it.
/// The pair must move together — unlike the main-window edit
/// dialogs, whose stored value is fixed for the dialog's life,
/// a Browse pick here replaces the verbatim path, so the display
/// it is judged against is recaptured from the field after the
/// pick lands. Judging a pick's untouched display against the
/// open-time text would read it as an edit and seed the mangled
/// spelling's folder on the next Browse; judging an edit
/// against the verbatim path by normalised spelling alone (the
/// old check) seeded the captured folder when the field had
/// been edited to a spelling that normalises alike.
pub struct EditBrowseSeed {
    verbatim: Option<PathBuf>,
    display: String,
}

impl EditBrowseSeed {
    /// `display` is the field text as first shown for `verbatim`
    /// (read back from the form, so any single-line mangle the
    /// field applied on load is already in it).
    pub fn new(display: String, verbatim: Option<PathBuf>) -> Self {
        Self { verbatim, display }
    }

    /// The verbatim path the draft commits while the field still
    /// shows its display spelling.
    pub fn verbatim_path(&self) -> Option<&Path> {
        self.verbatim.as_deref()
    }

    /// The field text as first displayed for the verbatim path;
    /// the commit draft carries it so an edit to a spelling that
    /// normalises alike is not mistaken for untouched (see
    /// [`HotkeyDraft::verbatim_display`]).
    pub fn display(&self) -> &str {
        &self.display
    }

    /// Folder to seed the picker in for the field's current text.
    pub fn seed_dir(&self, text: &str) -> Option<PathBuf> {
        browse_initial_dir_for_field_display(text, self.verbatim.as_deref(), &self.display)
    }

    /// A Browse pick landed in the field: the picked file becomes
    /// the verbatim path and `display` — the field text read back
    /// after the pick was written into it — the spelling it is
    /// judged untouched against.
    pub fn record_pick(&mut self, path: PathBuf, display: String) {
        self.verbatim = Some(path);
        self.display = display;
    }
}

/// Duplicate-chord rejection shared by the edit dialog and the
/// enable checkbox, in the same voice as the Settings hotkey
/// conflict messages.
pub const DUPLICATE_CHORD_MESSAGE: &str =
    "Sorry, you can't assign the same hotkey to another enabled launcher entry. \
     Choose a different hotkey, or disable the other entry first.";

/// Reject an edit that would arm a second enabled entry on a chord
/// another enabled entry already holds: registration is
/// first-wins, so one of the two would stay checked but silently
/// never fire. Only a chord *change* into the conflict rejects —
/// a stored duplicate whose chord the draft leaves exactly as-is
/// stays saveable for unrelated edits, and a disabled entry (not
/// armed; enabling it is where the conflict is refused) or an
/// unbound draft chord never conflicts. Chords compare as
/// registration sees them: the draft's sanitized VK and
/// canonical modifiers against each other entry's
/// stored VK/modifiers by effective chord: a Win-bit holder is a
/// different chord, stray modifier bits arm identically and so
/// collide, and VKs compare through `canonical_hotkey_vk`, because
/// alias spellings of one physical key (generic vs left-hand
/// modifiers, Print vs Snapshot) grab the same key.
pub fn validate_no_duplicate_chord<'a>(
    current: &HotkeyEntry,
    draft: &HotkeyDraft,
    others: impl IntoIterator<Item = &'a HotkeyEntry>,
) -> Result<(), &'static str> {
    if !current.enabled {
        return Ok(());
    }
    let vk = sanitize_hotkey_vk(draft.vk);
    let modifier = draft.modifier & LAUNCHER_MOD_MASK;
    if vk == 0
        || (canonical_hotkey_vk(sanitize_hotkey_vk(current.vk)) == canonical_hotkey_vk(vk)
            && HotkeyModifiers(current.modifier).canonical().0 == modifier)
    {
        return Ok(());
    }
    if others.into_iter().any(|other| {
        other.enabled
            && canonical_hotkey_vk(sanitize_hotkey_vk(other.vk)) == canonical_hotkey_vk(vk)
            && HotkeyModifiers(other.modifier).canonical().0 == modifier
    }) {
        return Err(DUPLICATE_CHORD_MESSAGE);
    }
    Ok(())
}

/// Reject an edit that would arm an enabled entry on the main
/// window's Record / Step-by-step chord (see
/// [`main_hotkey_conflict`]). Same transition semantics as
/// [`validate_no_duplicate_chord`]: only a chord *change* into the
/// conflict rejects, so a stored entry already on that chord stays
/// saveable for unrelated edits, and a disabled entry (enabling it
/// is where the conflict is refused) or an unbound draft chord
/// never conflicts.
pub fn validate_no_main_hotkey_conflict(
    current: &HotkeyEntry,
    draft: &HotkeyDraft,
    settings: &Settings,
) -> Result<(), &'static str> {
    if !current.enabled {
        return Ok(());
    }
    let vk = sanitize_hotkey_vk(draft.vk);
    let modifier = draft.modifier & LAUNCHER_MOD_MASK;
    if vk == 0
        || (canonical_hotkey_vk(sanitize_hotkey_vk(current.vk)) == canonical_hotkey_vk(vk)
            && HotkeyModifiers(current.modifier).canonical().0 == modifier)
    {
        return Ok(());
    }
    match main_hotkey_conflict(vk, modifier, settings) {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

/// `MacroHotkey.OpenForEditing` OK path end-to-end: validate the draft,
/// then [`LauncherRuntime::update_entry`] (which unregisters the old
/// chord and registers the new one — equivalent to C#'s
/// UnregisterAll/RegisterAll around a single changed entry). Returns the
/// validation error without touching the store, like a cancelled dialog.
/// A chord change onto another enabled entry's chord (including an
/// armed deleted-entry ghost, which keeps its OS registration)
/// rejects with [`DUPLICATE_CHORD_MESSAGE`] — see
/// [`validate_no_duplicate_chord`]. Moving onto the main window's
/// Record / Step-by-step chord rejects likewise — see
/// [`validate_no_main_hotkey_conflict`]; `settings` is the shared
/// store as currently persisted, so a Record chord changed in the
/// recorder since the launcher started is honoured.
///
/// Chord conflicts are validated BEFORE the path: on an invalid-path
/// failure the shell sticks the draft fields onto the entry anyway
/// (the failed-OK quirk, [`HotkeyDraft::apply_unchecked`]), so
/// reporting the path error first for a draft that ALSO moves onto a
/// conflicting chord would write exactly the chord the conflict
/// refusal exists to keep unarmed — and a later Cancel would leave
/// it stored and re-registered first-wins. Reporting the conflict
/// first keeps the refusal airtight; once the chord is fixed, the
/// next OK surfaces the path error as usual.
pub fn commit_edit(
    runtime: &LauncherRuntime,
    index: usize,
    draft: &HotkeyDraft,
    settings: &Settings,
) -> Result<(), &'static str> {
    let entries = runtime.entries();
    let mut entry = match entries.get(index) {
        Some(entry) => entry.clone(),
        None => return Ok(()),
    };
    let ghosts = runtime.armed_ghost_entries();
    validate_no_duplicate_chord(
        &entries[index],
        draft,
        entries
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, other)| other)
            .chain(ghosts.iter()),
    )?;
    validate_no_main_hotkey_conflict(&entries[index], draft, settings)?;
    draft.commit(&mut entry)?;
    runtime.update_entry(index, entry);
    Ok(())
}

// ---------------- SettingsForm ----------------------------------------------

/// The five values `SettingsForm` edits, as plain Rust state (mirrors the
/// form's `auto-start`/`start-minimized`/`hide-play-wnd`/`abort-vk`/
/// `abort-mods` properties).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherSettingsDraft {
    /// `Settings.AutoStart` — launcher-only (see [`LauncherSettingsStore`]).
    pub auto_start: bool,
    /// `Settings.StartMinimized` — `StartLauncherMinimized`, default true.
    pub start_minimized: bool,
    /// `Settings.HidePlayWnd` — shared engine setting.
    pub hide_play_wnd: bool,
    /// `Settings.AbortPlayKey` — Windows VK code (0 = "None").
    pub abort_play_key: i32,
    /// `Settings.AbortPlayKeyMod` — engine `HotkeyModifiers` flags
    /// (Alt=1 Ctrl=2 Shift=4 Win=8).
    pub abort_play_key_mod: i32,
}

impl Default for LauncherSettingsDraft {
    /// `SettingsForm` field defaults before `SettingsForm_Load`: checkboxes
    /// unchecked except `start_minimized` isn't a C# field default — the
    /// real defaults come from [`settings_draft`]. This impl only exists so
    /// the struct can be built piecemeal; prefer [`settings_draft`].
    fn default() -> Self {
        Self {
            auto_start: false,
            start_minimized: true, // C# StartLauncherMinimized registry default
            hide_play_wnd: false,
            abort_play_key: 0,
            abort_play_key_mod: 0,
        }
    }
}

/// `SettingsForm_Load`: gather the five values from their canonical stores
/// — launcher `StartMinimized` from [`LauncherStore`], the shared engine
/// trio from [`Settings`] and `AutoStart` from
/// [`LauncherSettingsStore`].
pub fn settings_draft(
    store: &LauncherStore,
    settings: &Settings,
    auto_start: bool,
) -> LauncherSettingsDraft {
    LauncherSettingsDraft {
        auto_start,
        start_minimized: store.start_minimized,
        hide_play_wnd: settings.hide_play_wnd,
        // A garbage VK displays as "None"/"?" yet would commit back
        // verbatim; seed it unbound so display and commit agree
        // (load already sanitizes — this covers in-memory settings),
        // like `HotkeyDraft::from_entry`.
        abort_play_key: sanitize_hotkey_vk(settings.abort_play_key),
        abort_play_key_mod: (settings.abort_play_key_mod.0 & LAUNCHER_MOD_MASK),
    }
}

/// `SettingsForm_Load` straight from the runtime's persisted launcher
/// store + the on-disk engine settings (see module docs for why the live
/// engine settings aren't reachable through `LauncherRuntime`).
pub fn settings_draft_for_runtime(runtime: &LauncherRuntime) -> LauncherSettingsDraft {
    // Load the JSON store even when the probe wins for display:
    // the load records the merge base the commit's save defers
    // to, and it must be the seed-time file value — recording it
    // at commit time would make a stale draft look like a
    // deliberate change over a foreign edit.
    let file_auto_start = load_launcher_settings().auto_start;
    settings_draft(
        &runtime.store(),
        &settings_store::load_settings(),
        // `Settings` static ctor probes the Run key once at startup
        // (`GetValue(...) != ""`); the JSON store is only a fallback for
        // platforms with no login-item mechanism.
        auto_start_probe().unwrap_or(file_auto_start),
    )
}

/// Read the current form field values (call on `ok()`).
pub fn settings_draft_from_form(form: &LauncherSettingsForm) -> LauncherSettingsDraft {
    LauncherSettingsDraft {
        auto_start: form.get_auto_start(),
        start_minimized: form.get_start_minimized(),
        hide_play_wnd: form.get_hide_play_wnd(),
        abort_play_key: form.get_abort_vk(),
        abort_play_key_mod: form.get_abort_mods(),
    }
}

/// Push a draft into the form (`SettingsForm_Load` write side).
pub fn apply_settings_draft_to_form(draft: &LauncherSettingsDraft, form: &LauncherSettingsForm) {
    form.set_auto_start(draft.auto_start);
    form.set_start_minimized(draft.start_minimized);
    form.set_hide_play_wnd(draft.hide_play_wnd);
    form.set_abort_vk(draft.abort_play_key);
    form.set_abort_mods(draft.abort_play_key_mod);
}

/// `btnOk_Click` write side, in-memory: mutate the three stores exactly
/// like the specified setters (`Settings.AutoStart`, `Settings.StartMinimized`,
/// `Settings.AbortPlayKey(+Mod)`, `Settings.HidePlayWnd`), Win bit
/// included; only stray modifier bits are masked.
pub fn apply_settings_draft(
    store: &mut LauncherStore,
    settings: &mut Settings,
    auto_start: &mut LauncherSettingsStore,
    draft: &LauncherSettingsDraft,
) {
    auto_start.auto_start = draft.auto_start;
    store.start_minimized = draft.start_minimized;
    settings.abort_play_key = sanitize_hotkey_vk(draft.abort_play_key);
    settings.abort_play_key_mod = HotkeyModifiers(draft.abort_play_key_mod & LAUNCHER_MOD_MASK);
    settings.hide_play_wnd = draft.hide_play_wnd;
}

/// Verbatim conflict text shared with the main Settings dialog's
/// `ValidateHotkeys` abort-vs-Play/Pause check.
pub const ABORT_PAUSE_CONFLICT_MESSAGE: &str =
    "Sorry, you can't assign the same hotkey to 'Abort playback' and 'Play/Pause'";

/// The one duplicate-chord check this dialog owes: it edits only
/// `AbortPlayKey`, but the playback engine arms that chord alongside
/// `PausePlayKey` (set in the main Settings dialog / the shared
/// store), and registration is first-wins — abort registers first,
/// so an identical chord silently kills Play/Pause (pause, resume
/// and restart-by-hotkey) for every launcher playback. Semantics
/// mirror the main dialog exactly: chords compare on
/// `(vk, modifiers)` with canonical modifiers (Win included, so
/// Win+Ctrl abort next to Ctrl Play/Pause is no conflict), and an
/// unbound abort chord
/// (`vk == 0`, via Backspace/Delete or a modifier-only capture;
/// out-of-range VKs sanitize to unbound) never conflicts. A
/// stored abort chord that already equals Play/Pause
/// (hand-edited / older version) also passes while the draft
/// leaves it untouched, so unrelated edits still save; only
/// changing the abort chord onto Play/Pause rejects. VKs compare
/// through `canonical_hotkey_vk`: an alias spelling of the
/// Play/Pause key (generic vs left-hand modifier, Print vs
/// Snapshot) grabs the same physical key and kills it just the
/// same. The
/// other main-dialog pairs need no launcher counterpart — Record /
/// Abort-record / Step-by-step are never armed during launcher
/// playback, and launcher macro entries unregister for the run, so
/// reusing their chord for abort is the idle-launches /
/// playing-aborts behaviour, not a collision.
pub fn validate_settings_draft(
    draft: &LauncherSettingsDraft,
    settings: &Settings,
) -> Result<(), &'static str> {
    let abort_vk = sanitize_hotkey_vk(draft.abort_play_key);
    let abort_mods = draft.abort_play_key_mod & LAUNCHER_MOD_MASK;
    // Effective-chord unchanged, like the main dialog: respelling
    // a stored abort chord to its alias VK arms the same chord,
    // so a pre-existing conflict stays exempt.
    let unchanged_from_stored = canonical_hotkey_vk(abort_vk)
        == canonical_hotkey_vk(sanitize_hotkey_vk(settings.abort_play_key))
        && abort_mods == settings.abort_play_key_mod.0 & LAUNCHER_MOD_MASK;
    if abort_vk != 0
        && !unchanged_from_stored
        && canonical_hotkey_vk(abort_vk)
            == canonical_hotkey_vk(sanitize_hotkey_vk(settings.pause_play_key))
        && abort_mods == settings.pause_play_key_mod.0 & LAUNCHER_MOD_MASK
    {
        return Err(ABORT_PAUSE_CONFLICT_MESSAGE);
    }
    Ok(())
}

/// Why a launcher Settings OK did not take effect; the dialog stays
/// open in both cases, mirroring the main dialog's
/// `SettingsCommitError` split so a hotkey conflict is never
/// reported as a save failure.
#[derive(Debug)]
pub enum LauncherSettingsCommitError {
    /// Abort chord duplicates Play/Pause — verbatim MessageBox text.
    /// Nothing was persisted or applied.
    Conflict(&'static str),
    /// Persisting failed; earlier steps were rolled back unless
    /// the message names what could not be.
    Persist(io::Error),
}

/// Resolve a Settings draft against the state current at commit
/// time. A field the user changed since the dialog seeded
/// (`seed`) commits the draft; a field left untouched commits
/// the current state instead of the stale seed, so a foreign
/// edit made while the dialog was open is not overwritten by an
/// unrelated OK. `StartMinimized` is the exception: the
/// `launcher.json` three-way merge owns it, so the draft passes
/// through (untouched, it equals the seed and the merge defers
/// to disk) and the merged value is adopted after the save.
fn resolve_settings_commit(
    seed: &LauncherSettingsDraft,
    draft: &LauncherSettingsDraft,
    current: &Settings,
    current_auto_start: bool,
) -> LauncherSettingsDraft {
    let abort_changed = sanitize_hotkey_vk(draft.abort_play_key) != seed.abort_play_key
        || draft.abort_play_key_mod & LAUNCHER_MOD_MASK != seed.abort_play_key_mod;
    LauncherSettingsDraft {
        auto_start: if draft.auto_start != seed.auto_start {
            draft.auto_start
        } else {
            current_auto_start
        },
        start_minimized: draft.start_minimized,
        hide_play_wnd: if draft.hide_play_wnd != seed.hide_play_wnd {
            draft.hide_play_wnd
        } else {
            current.hide_play_wnd
        },
        abort_play_key: if abort_changed {
            sanitize_hotkey_vk(draft.abort_play_key)
        } else {
            sanitize_hotkey_vk(current.abort_play_key)
        },
        abort_play_key_mod: if abort_changed {
            draft.abort_play_key_mod & LAUNCHER_MOD_MASK
        } else {
            current.abort_play_key_mod.0 & LAUNCHER_MOD_MASK
        },
    }
}

/// `btnOk_Click` end-to-end: validate the abort chord against the
/// stored Play/Pause chord ([`validate_settings_draft`] — on
/// conflict nothing persists and the caller keeps the dialog open,
/// like the main Settings dialog), then persist all five values.
/// Writes `launcher_settings.json` (AutoStart), `launcher.json` via
/// the runtime (StartMinimized) and `settings.json` (the shared
/// engine trio) — the same stores [`settings_draft_for_runtime`]
/// reads. Returns the first I/O error (the specified registry
/// setters swallow errors; we surface them like
/// `settings_store::save_settings`).
///
/// The engine trio is also pushed into the running
/// [`LauncherRuntime`]'s playback engine — the specified `Settings` setters are
/// read live by `PlaybackForm`, so no restart is needed.
///
/// `runtime.save_store()` (not `save()`): C# writes `Hotkey{n}*`
/// registry values only in `SaveHotkeysToRegistry` on `FormClosing`,
/// so the HKCU hotkey export is deferred to the close path — the JSON
/// store and `StartLauncherMinimized` still persist immediately.
/// One persist step of [`commit_settings`]: name, apply, and the
/// rollback that restores the pre-commit value if a later step
/// fails.
type CommitStep = (
    &'static str,
    Box<dyn FnMut() -> io::Result<()>>,
    Box<dyn FnMut() -> io::Result<()>>,
);

/// Run commit steps in order; on failure roll the already-applied
/// steps back newest-first (best effort). A failed OK therefore
/// leaves no partial commit behind — the dialog's "Cancel to
/// discard" is true, disk matches the live runtime, and reopening
/// shows the old values — unless a rollback itself fails, in
/// which case the error names what is still saved. Every step is
/// idempotent, so pressing OK again after fixing the cause is
/// always safe.
fn run_commit_steps(steps: Vec<CommitStep>) -> io::Result<()> {
    let mut done: Vec<CommitStep> = Vec::new();
    for (name, mut apply, rollback) in steps {
        match apply() {
            Ok(()) => done.push((name, apply, rollback)),
            Err(e) => {
                let had_done = !done.is_empty();
                let mut unrolled: Vec<String> = Vec::new();
                for (done_name, _, mut rollback) in done.into_iter().rev() {
                    if let Err(re) = rollback() {
                        unrolled.push(format!("{done_name}: {re}"));
                    }
                }
                let detail = if unrolled.is_empty() {
                    if had_done {
                        " (earlier changes were rolled back)".to_string()
                    } else {
                        String::new()
                    }
                } else {
                    format!(
                        " (already saved and could not be rolled back: {})",
                        unrolled.join(", ")
                    )
                };
                return Err(io::Error::new(
                    e.kind(),
                    format!("{name} failed: {e}{detail}"),
                ));
            }
        }
    }
    Ok(())
}

pub fn commit_settings(
    runtime: &LauncherRuntime,
    seed: &LauncherSettingsDraft,
    draft: &LauncherSettingsDraft,
) -> Result<(), LauncherSettingsCommitError> {
    // U6: persist the JSON stores FIRST and apply the OS autostart
    // registration LAST. Previously `apply_auto_start` ran first and
    // its failure was only logged, so a save error midway left the OS
    // registration flipped while the dialog closed as if saved.
    // Each store step snapshots its pre-commit value and rolls back
    // if a later step (above all the autostart registration) fails,
    // so a failed OK commits nothing instead of half the dialog:
    // without the rollback, Cancel after the error still kept the
    // new abort chord/hide-play-wnd on disk (live engine on the old
    // values until restart) and the new StartMinimized in
    // launcher.json while the runtime — and the reopened dialog,
    // which seeds from it — showed the old one, until save-on-exit
    // silently reverted the file.
    let old_settings = settings_store::load_settings();
    // Read without recording a merge base: the base is the
    // seed-time load (see `settings_draft_for_runtime`), and
    // refreshing it here would make the stale draft look like a
    // deliberate change over a foreign edit.
    let old_launcher_settings = read_launcher_settings();
    // Fields the user left untouched resolve to the current
    // state, not the seed (see `resolve_settings_commit`).
    let resolved = resolve_settings_commit(
        seed,
        draft,
        &old_settings,
        auto_start_probe().unwrap_or(old_launcher_settings.auto_start),
    );
    // Validate BEFORE the first write: a conflict must leave every
    // store (and the live engine) untouched, not half-saved. The
    // resolved draft is validated — an untouched abort chord
    // commits the current stored chord, not the stale seed.
    validate_settings_draft(&resolved, &old_settings)
        .map_err(LauncherSettingsCommitError::Conflict)?;
    let mut settings = old_settings.clone();
    settings.abort_play_key = sanitize_hotkey_vk(resolved.abort_play_key);
    settings.abort_play_key_mod = HotkeyModifiers(resolved.abort_play_key_mod & LAUNCHER_MOD_MASK);
    settings.hide_play_wnd = resolved.hide_play_wnd;
    let new_launcher_settings = LauncherSettingsStore {
        auto_start: resolved.auto_start,
    };
    // Persist `StartLauncherMinimized` through a store CLONE: mutating
    // the runtime first meant a failed save + Cancel still left the
    // new value in memory, and the save-on-exit then persisted the
    // cancelled change. The runtime only adopts it once every step
    // succeeded — and adopts the merged value the save wrote,
    // which may carry a foreign edit the draft never saw.
    let old_store = runtime.store();
    let mut new_store = old_store.clone();
    new_store.start_minimized = resolved.start_minimized;
    let settings_to_save = settings.clone();
    // The merged values the store steps actually wrote, captured
    // for the steps that must mirror them: the OS registration
    // applies the merged AutoStart, and the runtime adopts the
    // merged StartMinimized — never the raw draft.
    let effective_auto_start = std::rc::Rc::new(std::cell::Cell::new(None));
    let merged_minimized = std::rc::Rc::new(std::cell::Cell::new(None));
    let capture_auto_start = std::rc::Rc::clone(&effective_auto_start);
    let capture_minimized = std::rc::Rc::clone(&merged_minimized);
    let apply_auto_start = std::rc::Rc::clone(&effective_auto_start);
    let resolved_auto_start = resolved.auto_start;
    run_commit_steps(vec![
        (
            "settings.json",
            Box::new(move || settings_store::save_settings(&settings_to_save)),
            Box::new(move || settings_store::save_settings(&old_settings)),
        ),
        (
            "launcher_settings.json",
            Box::new(move || {
                save_launcher_settings(&new_launcher_settings).map(|effective| {
                    capture_auto_start.set(Some(effective));
                })
            }),
            Box::new(move || save_launcher_settings(&old_launcher_settings).map(|_| ())),
        ),
        (
            "launcher.json",
            Box::new(move || {
                new_store.save_store().map(|merged| {
                    capture_minimized.set(Some(merged.start_minimized));
                })
            }),
            Box::new(move || old_store.save_store().map(|_| ())),
        ),
        // `Settings.AutoStart` setter — writes/deletes the OS
        // login-item registration, only once every store above
        // persisted. Last step, so its own rollback never runs; a
        // failure inside it (e.g. Run value written, StartupApproved
        // flip refused) leaves the probe showing the real state and
        // a retry idempotently completes it.
        (
            "autostart registration",
            Box::new(move || {
                apply_auto_start_platform(apply_auto_start.get().unwrap_or(resolved_auto_start))
            }),
            Box::new(|| Ok(())),
        ),
    ])
    .map_err(LauncherSettingsCommitError::Persist)?;
    runtime.set_start_minimized(merged_minimized.get().unwrap_or(resolved.start_minimized));
    // Live engine settings likewise apply only after every persist
    // step succeeded — a failed OK + Cancel must not leave the new
    // abort chord/hide-play-wnd active for the rest of the session.
    runtime.apply_engine_settings(&settings);
    Ok(())
}

// ---------------- AutoStart (login item) -------------------------------------
//
// `Settings.AutoStart` setter:
// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value
// "OpenMacroRecorder Hotkey Launcher" = `Assembly.Location` (set),
// `DeleteValue` inside try/catch (clear). Platform equivalents: the
// same Run key on Windows, a `~/Library/LaunchAgents` plist on macOS
// (documented substitution — no login-items API is wired). Both take
// effect at next logon, like the Run key.
//
// Deliberate divergence from the reference probe (same class as the
// Linux `Hidden`/`X-GNOME-Autostart-enabled` handling below): the
// reference only checks that the Run value exists. Turning the entry
// off in Task Manager's Startup tab leaves the Run value in place
// and records the disable under `Explorer\StartupApproved\Run`, and
// `launchctl disable` likewise leaves the LaunchAgent plist in
// place — probing mere existence showed the checkbox checked for an
// entry that no longer autostarts. The probes below therefore also
// read that disabled state, and re-checking the box clears it
// (writing the Run value / plist alone would not re-enable an entry
// the OS was told to keep off).

/// Run-key command line for the launcher exe. Quoted: an install
/// under `C:\Program Files\...` (the default) otherwise makes the
/// shell try to run `C:\Program` at logon and autostart silently
/// never happens. Divergence from the unquoted specified value,
/// same fix as the `.mcr` association open command.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_run_value(exe: &str) -> String {
    format!("\"{exe}\"")
}

/// Whether a `RegQueryValueExW` result for the Run value means
/// autostart is registered (`GetValue(name, "") != ""`).
/// `ERROR_MORE_DATA` (234) means the value exists but overflowed
/// the probe buffer — a long install path (>~510 UTF-16 units
/// quoted) probed as *disabled*, so the checkbox showed unchecked
/// and an unrelated Settings OK deleted the live registration.
/// A stored value without a trailing NUL still counts: any
/// non-zero byte is content, only `""` (bare NUL / empty) is not.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_value_present(rc: u32, data: &[u8]) -> bool {
    const ERROR_MORE_DATA: u32 = 234;
    rc == ERROR_MORE_DATA || (rc == 0 && data.iter().any(|&b| b != 0))
}

/// Run-value name on Windows and launchd `Label` on macOS.
#[cfg(any(windows, target_os = "macos", test))]
const AUTOSTART_LABEL: &str = "OpenMacroRecorder Hotkey Launcher";

/// Whether a `StartupApproved\Run` binary value marks the entry
/// disabled. Task Manager writes 12 bytes: first byte `0x02` =
/// enabled, `0x03` = disabled (the remaining bytes then hold the
/// disable time); in general an odd first byte is disabled and an
/// even one enabled. No value at all means never toggled = enabled,
/// which the caller handles by only calling this on present data.
#[cfg(any(windows, test))]
fn startup_approved_disabled(data: &[u8]) -> bool {
    data.first().is_some_and(|b| b & 1 == 1)
}

/// Windows probe composition (pure, so Linux tests pin it): the
/// checkbox is on only when the Run value is registered AND no
/// `StartupApproved\Run` record disables it. A missing approved
/// record means never toggled in Task Manager = enabled.
#[cfg(any(windows, test))]
fn windows_auto_start_probe_value(run_data: Option<&[u8]>, approved_data: Option<&[u8]>) -> bool {
    run_data.is_some_and(|data| run_value_present(0, data))
        && !approved_data.is_some_and(startup_approved_disabled)
}

/// Whether `launchctl print-disabled gui/<uid>` output carries a
/// disabled override for `label`. The output lists every explicit
/// override, enabled ones included (`"label" => enabled`, older
/// releases `=> false`; disabled is `=> disabled`, older `=> true`),
/// so the whole trimmed line must match — a bare label grep would
/// also hit the enabled record `launchctl enable` leaves behind.
#[cfg(any(target_os = "macos", test))]
fn launchd_override_disabled(text: &str, label: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line == format!("\"{label}\" => disabled") || line == format!("\"{label}\" => true")
    })
}

/// Whether a LaunchAgent plist carries `<key>Disabled</key>` with a
/// true value (launchd then refuses to load it even without a
/// `launchctl disable` override). Our own plist never writes the
/// key; this covers a hand-edited one.
#[cfg(any(target_os = "macos", test))]
fn launch_agent_plist_disabled(text: &str) -> bool {
    let Some(rest) = text.split("<key>Disabled</key>").nth(1) else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with("<true/>") || rest.starts_with("<true />")
}

/// macOS probe composition for a present plist (pure, so Linux
/// tests pin it): on only when neither the plist's own `Disabled`
/// key nor a `launchctl disable` override turns it off. Unknown
/// override state (`None`, `print-disabled` failed) is not read as
/// disabled.
#[cfg(any(target_os = "macos", test))]
fn launch_agent_probe_value(plist_disabled: bool, override_disabled: Option<bool>) -> bool {
    !plist_disabled && override_disabled != Some(true)
}

#[cfg(windows)]
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

/// Where Task Manager's Startup tab records an entry turned off
/// there (the Run value itself stays).
#[cfg(windows)]
const STARTUP_APPROVED_RUN_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Raw bytes of an HKCU value, `None` when the key/value is absent
/// or unreadable.
#[cfg(windows)]
fn reg_query_value(sub_key: &str, value_name: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
    };
    let sub_key = wide(sub_key);
    let value_name = wide(value_name);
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
    let result = (|| {
        let mut len = 0u32;
        let rc = unsafe {
            RegQueryValueExW(
                hk,
                value_name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let mut rc = unsafe {
            RegQueryValueExW(
                hk,
                value_name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        // ERROR_MORE_DATA: the value grew between the sizing call
        // and the read (or is simply long) — `len` now holds the
        // required size, so resize and retry once instead of
        // reporting a present value as absent.
        if rc == 234 {
            buf.resize(len as usize, 0);
            rc = unsafe {
                RegQueryValueExW(
                    hk,
                    value_name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    buf.as_mut_ptr(),
                    &mut len,
                )
            };
        }
        (rc == 0).then(|| {
            buf.truncate(len as usize);
            buf
        })
    })();
    unsafe {
        RegCloseKey(hk);
    }
    result
}

/// Set an HKCU value, creating the key if needed.
#[cfg(windows)]
fn reg_set_value(sub_key: &str, value_name: &str, ty: u32, data: &[u8]) -> io::Result<()> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY,
        KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
    };
    let sub_key = wide(sub_key);
    let value_name = wide(value_name);
    let mut hk: HKEY = std::ptr::null_mut();
    let mut disp: u32 = 0;
    // SAFETY: standard registry calls; buffers are NUL-terminated UTF-16.
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
            std::ptr::null(),
            &mut hk,
            &mut disp,
        )
    };
    if rc != 0 || hk.is_null() {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let rc = unsafe {
        RegSetValueExW(
            hk,
            value_name.as_ptr(),
            0,
            ty,
            data.as_ptr(),
            data.len() as u32,
        )
    };
    unsafe {
        RegCloseKey(hk);
    }
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

/// `AutoStart` apply errors propagate to [`commit_settings`], which
/// reports them to the user (U6) instead of log-and-continue.
#[cfg(windows)]
fn apply_auto_start_platform(enabled: bool) -> io::Result<()> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_BINARY, REG_SZ,
    };
    if enabled {
        let exe = std::env::current_exe()?;
        let data = wide(&windows_run_value(&exe.to_string_lossy()));
        let bytes: Vec<u8> = data.iter().flat_map(|u| u.to_le_bytes()).collect();
        reg_set_value(RUN_KEY, AUTOSTART_LABEL, REG_SZ, &bytes)?;
        // An entry turned off in Task Manager stays off until its
        // StartupApproved record flips back — writing the Run value
        // alone would leave the checkbox checked but nothing
        // autostarting. Only touch the record when it actually
        // disables the entry, so a fresh registration leaves no
        // StartupApproved footprint.
        if reg_query_value(STARTUP_APPROVED_RUN_KEY, AUTOSTART_LABEL)
            .is_some_and(|data| startup_approved_disabled(&data))
        {
            // The 12-byte enabled record Task Manager itself writes.
            let mut approved = [0u8; 12];
            approved[0] = 0x02;
            reg_set_value(
                STARTUP_APPROVED_RUN_KEY,
                AUTOSTART_LABEL,
                REG_BINARY,
                &approved,
            )?;
        }
        return Ok(());
    }
    // Deleting the Run value is enough: a leftover StartupApproved
    // record is inert without it, and the enable path above clears
    // a disabling one if the box is checked again.
    let sub_key = wide(RUN_KEY);
    let value_name = wide(AUTOSTART_LABEL);
    let mut hk: HKEY = std::ptr::null_mut();
    // SAFETY: standard registry calls; buffers are NUL-terminated UTF-16.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hk,
        )
    };
    if rc != 0 || hk.is_null() {
        // No Run key at all — already unregistered (the reference
        // swallows delete failures the same way).
        return Ok(());
    }
    let rc = unsafe { RegDeleteValueW(hk, value_name.as_ptr()) };
    unsafe {
        RegCloseKey(hk);
    }
    // ERROR_FILE_NOT_FOUND (2) and ERROR_PATH_NOT_FOUND (3) are benign.
    if rc != 0 && rc != 2 && rc != 3 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const LAUNCH_AGENT_PLIST_FILE: &str = "com.openmacrorecorder.hotkeylauncher.plist";

#[cfg(target_os = "macos")]
fn launch_agent_plist_path() -> Option<PathBuf> {
    // A relative home counts as missing, never cwd-relative.
    openrecorder_engine::absolute_base_dir(directories::BaseDirs::new().map(|b| {
        b.home_dir()
            .join("Library/LaunchAgents")
            .join(LAUNCH_AGENT_PLIST_FILE)
    }))
}

/// `gui/<uid>` launchd domain target for this user.
#[cfg(target_os = "macos")]
fn launchd_gui_domain() -> String {
    extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid has no failure mode and no preconditions.
    format!("gui/{}", unsafe { getuid() })
}

/// Hard bound for one `launchctl` call. Both callers run
/// synchronously on the UI thread (the autostart probe when the
/// launcher Settings dialog opens / commits, and the enable call
/// inside the commit), so a wedged launchd must not hang the
/// dialog or the save forever. A healthy `launchctl` answers in
/// milliseconds; 3s matches the dialog-open listing-tool bound
/// (`capture_tool` in dialogs_edit4).
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const LAUNCHCTL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Most `launchctl print-disabled` output retained. The listing
/// carries one short line per explicit override, so 1 MiB is
/// tens of thousands of overrides; past it the probe reads as
/// unknown rather than parsing a truncated listing that could
/// hide our label past the cut and read as "not disabled".
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const LAUNCHCTL_MAX_STDOUT_BYTES: usize = 1024 * 1024;

/// One finished `launchctl` run. `stdout_complete` is false when
/// output arrived past the retention cap (or was still in flight
/// after the bounded post-exit grace), so a caller parsing the
/// listing must treat it as unknown, never as a full listing.
#[cfg(any(target_os = "macos", test))]
struct LaunchctlRun {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stdout_complete: bool,
}

/// Run `launchctl` (or, in tests, a stand-in program) bounded:
/// stdin/stderr null, stdout drained concurrently with only the
/// first `cap` bytes retained, and a hard `timeout` after which
/// the child is killed and reaped with a bounded grace. `Ok(None)`
/// means the timeout fired and the verdict is unknown; a spawn
/// failure stays an `Err`, exactly as the previous
/// `.output()` / `.status()` calls reported it.
#[cfg(any(target_os = "macos", test))]
fn run_launchctl(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
    cap: usize,
) -> io::Result<Option<LaunchctlRun>> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    // Drain stdout concurrently, retaining only the first `cap`
    // bytes: reading after exit deadlocks a listing past the
    // ~64 KiB pipe buffer, and retaining without a cap lets a
    // spewing helper grow memory without bound. The drained
    // bytes live in a shared buffer so collecting them after
    // exit can be bounded — joining the reader would wait for
    // pipe EOF, which a grandchild inheriting stdout could
    // delay arbitrarily past the timeout.
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(io::Error::other("launchctl stdout unavailable"));
    };
    // (retained bytes, whether anything arrived past the cap)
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
                        let mut drained = drained.lock().unwrap_or_else(|e| e.into_inner());
                        let room = cap.saturating_sub(drained.0.len());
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
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Bounded grace for output still in flight; a
                // grandchild holding stdout open must not stall
                // the caller, and a listing still incomplete
                // after the grace reads as unknown, not partial.
                let grace = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while std::time::Instant::now() < grace
                    && !drain_done.load(std::sync::atomic::Ordering::Relaxed)
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let drained = drained.lock().unwrap_or_else(|e| e.into_inner());
                return Ok(Some(LaunchctlRun {
                    status,
                    stdout: drained.0.clone(),
                    stdout_complete: !drained.1
                        && drain_done.load(std::sync::atomic::Ordering::Relaxed),
                }));
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                // Kill and reap with a bounded grace: a plain
                // `wait()` after the kill would re-open the hang
                // for a child stuck uninterruptible. Giving up
                // leaves at most a zombie; the verdict is
                // unknown either way.
                let _ = child.kill();
                let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) if std::time::Instant::now() >= reap_deadline => break,
                        Ok(None) => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                }
                return Ok(None);
            }
            Err(e) => {
                let _ = child.kill();
                return Err(e);
            }
        }
    }
}

/// Whether launchd holds a persistent disabled override for our
/// label (`launchctl disable`, kept outside the plist). `None`
/// when `launchctl print-disabled` itself fails — unknown, never
/// read as disabled.
#[cfg(target_os = "macos")]
fn launchd_disabled_override() -> Option<bool> {
    let run = run_launchctl(
        "/bin/launchctl",
        &["print-disabled", &launchd_gui_domain()],
        LAUNCHCTL_TIMEOUT,
        LAUNCHCTL_MAX_STDOUT_BYTES,
    )
    .ok()??;
    if !run.status.success() || !run.stdout_complete {
        return None;
    }
    Some(launchd_override_disabled(
        &String::from_utf8_lossy(&run.stdout),
        AUTOSTART_LABEL,
    ))
}

#[cfg(target_os = "macos")]
fn apply_auto_start_platform(enabled: bool) -> io::Result<()> {
    let dir = openrecorder_engine::absolute_base_dir(
        directories::BaseDirs::new().map(|b| b.home_dir().join("Library/LaunchAgents")),
    )
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home dir"))?;
    let plist = dir.join(LAUNCH_AGENT_PLIST_FILE);
    if !enabled {
        // Removing the plist is enough: a leftover disabled
        // override is inert without it, and the enable path below
        // clears it if the box is checked again.
        return match std::fs::remove_file(&plist) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
    }
    openrecorder_app::ensure_shared_dir(&dir)?;
    let exe = std::env::current_exe()?;
    // XML text-node escaping — `&` first so the entities aren't
    // double-escaped; `"`/`'` are legal unescaped in text but quoting
    // them keeps the `<string>` payload unambiguous for plist readers.
    let escaped = exe
        .display()
        .to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;");
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         \x20 <key>Label</key><string>{AUTOSTART_LABEL}</string>\n\
         \x20 <key>ProgramArguments</key><array>\n\
         \x20   <string>{escaped}</string>\n\
         \x20 </array>\n\
         \x20 <key>RunAtLoad</key><true/>\n\
         </dict></plist>\n"
    );
    // Atomic replace: a torn plist silently disables autostart.
    openrecorder_engine::write_file_atomic(&plist, body.as_bytes())?;
    // A `launchctl disable` override survives rewriting the plist
    // and launchd would still refuse to load it at login — clear it
    // when the user explicitly checks the box. Only when a disabled
    // override actually exists, so a fresh registration leaves no
    // explicit enabled record behind; when the override state is
    // unknown, try anyway but don't fail the save over it (the
    // plist alone autostarts whenever no override exists).
    let target = format!("{}/{AUTOSTART_LABEL}", launchd_gui_domain());
    match launchd_disabled_override() {
        Some(true) => {
            let run = run_launchctl(
                "/bin/launchctl",
                &["enable", &target],
                LAUNCHCTL_TIMEOUT,
                LAUNCHCTL_MAX_STDOUT_BYTES,
            )?;
            match run {
                Some(run) if run.status.success() => {}
                Some(run) => {
                    return Err(io::Error::other(format!(
                        "launchctl enable {target} failed ({}); \
                         the LaunchAgent plist was written but launchd \
                         still holds a disabled override for it",
                        run.status
                    )));
                }
                None => {
                    return Err(io::Error::other(format!(
                        "launchctl enable {target} timed out; \
                         the LaunchAgent plist was written but launchd \
                         may still hold a disabled override for it"
                    )));
                }
            }
        }
        None => {
            let _ = run_launchctl(
                "/bin/launchctl",
                &["enable", &target],
                LAUNCHCTL_TIMEOUT,
                LAUNCHCTL_MAX_STDOUT_BYTES,
            );
        }
        Some(false) => {}
    }
    Ok(())
}

/// XDG autostart entry file name under `$XDG_CONFIG_HOME/autostart`
/// (freedesktop autostart spec; U7 — previously Linux was a silent
/// no-op while the checkbox ticked and persisted).
#[cfg(target_os = "linux")]
const AUTOSTART_DESKTOP_FILE: &str = "openmacrorecorder-hotkey-launcher.desktop";

/// Whether a character in the program path forces the whole
/// `Exec` program token into double quotes (see
/// [`autostart_exec_value`]). Shared with the heal classifier,
/// which recognises an existing entry whose program token
/// carries such a character unquoted — written before the
/// writer quoted `=`/`[]`/`{}`/control characters, or by hand
/// — so the two can never drift apart.
#[cfg(any(target_os = "linux", test))]
fn autostart_exec_char_needs_quoting(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t'
            | '\n'
            | '\r'
            | '"'
            | '\''
            | '\\'
            | '>'
            | '<'
            | '~'
            | '|'
            | '&'
            | ';'
            | '$'
            | '*'
            | '?'
            | '#'
            | '('
            | ')'
            | '`'
            | '='
            | '['
            | ']'
            | '{'
            | '}'
    ) || c.is_control()
}

/// `Exec` value for the autostart entry: the launcher exe path,
/// quoted per the desktop-entry spec (same rule as the APP-1 `.mcr`
/// association entry in `crates/app/src/file_assoc.rs`, verified
/// against GLib): `%` doubles to `%%`; reserved characters force
/// double quotes, inside which `"`/`$`/backtick are written
/// `\\"`/`\\$`/`\\`` in the file (keyfile layer unescapes `\\`,
/// leaving the Exec-layer escape; a bare `\"` is an invalid
/// keyfile escape). A literal backslash needs FOUR backslashes
/// in the file (the string escape rule applies before the Exec
/// quoting rule): writing two collapsed `\\` in a directory
/// name to `\` and left `\"` unparseable. Newline/tab/CR use
/// the keyfile `\n`/`\t`/`\r` escapes, so they cannot break
/// out of the `Exec=` line and inject keys. The reserved set
/// also covers `=` and `[`/`]`/`{`/`}`, which the spec's list
/// omits: an unquoted `=` in the program path is prohibited
/// there (assignment-style parsers misread it), and unquoted
/// brackets/braces undergo shell pathname/brace expansion in
/// launchers that present the line to a shell — an exe under
/// `app[1]` expanded to a sibling `app1` and launched the
/// wrong program at login. Other control characters (vertical
/// tab, form feed, escape, DEL, …) likewise force quoting —
/// some Exec parsers treat them as argument whitespace — and
/// stay literal inside the quotes. Callers refuse a
/// non-UTF-8 exe path before writing (see
/// `apply_auto_start_linux_in`); `display()` here would
/// otherwise register a lossy replacement-character path.
#[cfg(any(target_os = "linux", test))]
fn autostart_exec_value(exe: &Path) -> String {
    let s = exe.display().to_string().replace('%', "%%");
    if !s.chars().any(autostart_exec_char_needs_quoting) {
        return s;
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\\\""),
            '$' => out.push_str("\\\\$"),
            '`' => out.push_str("\\\\`"),
            '\\' => out.push_str("\\\\\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The launcher app icon (128x128 PNG), embedded in the binary.
/// Autostart registration installs it under the XDG data home and
/// points the entry's `Icon` at it — a shipped binary has no icon
/// file on disk for the desktop to find otherwise (the entry used to
/// carry no `Icon` at all and showed a generic placeholder).
#[cfg(target_os = "linux")]
const EMBEDDED_LAUNCHER_ICON_PNG: &[u8] =
    include_bytes!("../../../assets/launcher/Icons/app_icon.png");

/// Installed-icon path relative to the XDG data home (hicolor theme
/// layout, matching the embedded PNG's 128x128 size).
#[cfg(any(target_os = "linux", test))]
const AUTOSTART_ICON_REL_PATH: &str = "icons/hicolor/128x128/apps/open-macro-recorder-launcher.png";

/// Canonical `Name`/`Comment` of the autostart entry. A heal
/// rewrite keeps a user-customised value instead (see
/// [`AutostartDesktopRestriction::user_keys`]); a value identical
/// to the canonical one is not carried, the rewrite re-emits it.
#[cfg(any(target_os = "linux", test))]
const AUTOSTART_ENTRY_NAME: &str = "OpenMacroRecorder Hotkey Launcher";
#[cfg(any(target_os = "linux", test))]
const AUTOSTART_ENTRY_COMMENT: &str = "Start the OpenMacroRecorder hotkey launcher at login";

/// Desktop-entry *string* value escaping (keyfile layer): a data
/// home containing a newline/backslash (legal in a Unix path, and
/// `$XDG_DATA_HOME` is user-controlled) otherwise breaks out of
/// the `Icon=` line and injects arbitrary keys — e.g. a spliced
/// `Hidden=true` silently disabling the autostart just written.
/// GLib unescapes `\\`/`\n`/`\t`/`\r` back to the real path, and
/// `\s` keeps leading/trailing spaces from value trimming.
#[cfg(any(target_os = "linux", test))]
fn desktop_string_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    for (i, c) in chars.iter().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            ' ' if chars[..i].iter().all(|p| *p == ' ')
                || chars[i + 1..].iter().all(|p| *p == ' ') =>
            {
                out.push_str("\\s")
            }
            _ => out.push(*c),
        }
    }
    out
}

/// `OnlyShowIn`/`NotShowIn` desktop restriction of an existing
/// XDG autostart entry, as the raw list values (last key wins),
/// plus the desktop-specific autostart gating/scheduling keys
/// (`AUTOSTART_PRESERVED_KEYS`), every other non-conflicting
/// user key/group the entry carries, and its `#` comment
/// lines. A heal rewrite preserves all of it: the user scoped autostart to those desktops (or
/// gated/delayed it, renamed it, gave it a custom icon,
/// categories, localised strings, actions, …) on purpose, and
/// rewriting an entry that includes the current desktop must
/// not silently widen it to every desktop, ungated and
/// undelayed, or strip the rest of their configuration. Only
/// the heal path preserves it — pressing OK in Settings is the
/// explicit re-register action and writes the plain
/// every-desktop entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)] // fields are read on Linux (and in tests) only
struct AutostartDesktopRestriction {
    only_show_in: Option<String>,
    not_show_in: Option<String>,
    extra_keys: Vec<(&'static str, String)>,
    /// Other `[Desktop Entry]` keys to carry over verbatim
    /// (raw value, last key wins, in last-occurrence order):
    /// unknown `X-…` keys, localised `Name[xx]`/`Comment[xx]`,
    /// `Categories`, `Keywords`, `StartupWMClass`, `Actions`,
    /// a still-parseable `TryExec` guard, and user-customised
    /// `Name`/`Comment`/`Icon`/`Terminal` (which then win over
    /// the canonical values the rewrite would otherwise emit).
    /// Keys that would disable the healed entry or bypass its
    /// healed `Exec` are never carried (see
    /// `autostart_desktop_restriction`).
    user_keys: Vec<(String, String)>,
    /// `#` comment lines before the first group header (or
    /// inside a group whose header cannot be carried), verbatim
    /// and in order: the user's notes, and any configuration
    /// they commented out, which a heal must neither lose nor
    /// resurrect as an active key.
    preamble_comment_lines: Vec<String>,
    /// `#` comment lines inside `[Desktop Entry]`, verbatim
    /// and in order (see `preamble_comment_lines`).
    comment_lines: Vec<String>,
    /// Groups other than `[Desktop Entry]` (above all
    /// `[Desktop Action …]`, which an `Actions` key points at),
    /// as `(group name, keys, comment lines)` with the same
    /// verbatim / last-key-wins rule, so a preserved `Actions`
    /// list never dangles over dropped action definitions.
    extra_groups: Vec<(String, Vec<(String, String)>, Vec<String>)>,
    /// The entry's `Exec` carried the launcher's one meaningful
    /// argument, `nominimize`, as its first argument: the heal
    /// rewrite re-emits it after the healed program instead of
    /// silently reverting the user to a minimised start. (Any
    /// other argument is a usage error at launch, so dropping
    /// it on heal only repairs the entry.)
    exec_nominimize: bool,
}

/// Desktop-specific autostart keys that gate, order or delay
/// the launch, preserved verbatim across a heal rewrite (see
/// [`AutostartDesktopRestriction`]): a KDE condition that can
/// keep the entry from running at all, the KDE/GNOME phase
/// ordering, the GNOME/MATE start delay, and LXQt's
/// wait-for-tray gate. Dropping any of them would widen or
/// retime an autostart the user configured deliberately, the
/// same widening preserving `OnlyShowIn` exists to prevent.
#[cfg(any(target_os = "linux", test))]
const AUTOSTART_PRESERVED_KEYS: &[&str] = &[
    "X-KDE-autostart-condition",
    "X-KDE-autostart-after",
    "X-GNOME-Autostart-Phase",
    "X-GNOME-Autostart-Delay",
    "X-MATE-Autostart-Delay",
    "X-LXQt-Need-Tray",
];

/// Full text of the XDG autostart `.desktop` entry. `Icon` is
/// omitted when no installed icon is available (generic fallback,
/// never a dangling path), and likewise for a non-UTF-8 icon
/// path — the entry is UTF-8 and a lossy path points nowhere.
#[cfg(test)]
fn autostart_desktop_entry_text(exe: &Path, icon: Option<&Path>) -> String {
    autostart_desktop_entry_text_with_restriction(exe, icon, None)
}

#[cfg(any(target_os = "linux", test))]
fn autostart_desktop_entry_text_with_restriction(
    exe: &Path,
    icon: Option<&Path>,
    restriction: Option<&AutostartDesktopRestriction>,
) -> String {
    // A preserved user key wins over the canonical value for
    // the same key (custom `Name`/`Comment`/`Icon`/`Terminal`):
    // emitting both would duplicate the key, and emitting only
    // the canonical one is the loss this preservation exists
    // to prevent.
    let user_has =
        |key: &str| restriction.is_some_and(|r| r.user_keys.iter().any(|(k, _)| k == key));
    let mut text = String::new();
    if let Some(restriction) = restriction {
        for comment in &restriction.preamble_comment_lines {
            text.push_str(comment);
            text.push('\n');
        }
    }
    text.push_str("[Desktop Entry]\n");
    if let Some(restriction) = restriction {
        for comment in &restriction.comment_lines {
            text.push_str(comment);
            text.push('\n');
        }
    }
    text.push_str("Type=Application\n");
    if !user_has("Name") {
        text.push_str(&format!("Name={AUTOSTART_ENTRY_NAME}\n"));
    }
    if !user_has("Comment") {
        text.push_str(&format!("Comment={AUTOSTART_ENTRY_COMMENT}\n"));
    }
    text.push_str(&format!(
        "Exec={}{}\n",
        autostart_exec_value(exe),
        if restriction.is_some_and(|r| r.exec_nominimize) {
            " nominimize"
        } else {
            ""
        }
    ));
    if !user_has("Icon") {
        if let Some(icon) = icon.and_then(|p| p.to_str()) {
            text.push_str(&format!("Icon={}\n", desktop_string_value(icon)));
        }
    }
    // Preserved verbatim from the healed entry: comment lines
    // above (validated when read back — a `#` line, no control
    // characters, within the caps, so it stays a comment and
    // cannot break out of its own line) and the values here,
    // also validated when read back (see
    // `autostart_desktop_restriction` — plain desktop-name
    // lists for the restriction, a plausible key and valid
    // keyfile escapes for user keys), so they cannot break out
    // of their own line.
    if let Some(restriction) = restriction {
        if let Some(only) = &restriction.only_show_in {
            text.push_str(&format!("OnlyShowIn={only}\n"));
        }
        if let Some(not) = &restriction.not_show_in {
            text.push_str(&format!("NotShowIn={not}\n"));
        }
        for (key, value) in &restriction.extra_keys {
            text.push_str(&format!("{key}={value}\n"));
        }
        for (key, value) in &restriction.user_keys {
            text.push_str(&format!("{key}={value}\n"));
        }
    }
    if !user_has("Terminal") {
        text.push_str("Terminal=false\n");
    }
    text.push_str("X-GNOME-Autostart-enabled=true\n");
    // Extra groups last: everything above belongs to
    // `[Desktop Entry]`, and a group header would end it.
    if let Some(restriction) = restriction {
        for (group, keys, comments) in &restriction.extra_groups {
            text.push_str(&format!("[{group}]\n"));
            for comment in comments {
                text.push_str(comment);
                text.push('\n');
            }
            for (key, value) in keys {
                text.push_str(&format!("{key}={value}\n"));
            }
        }
    }
    text
}

/// Write/remove the autostart entry inside `dir` (split out for
/// tests). `data_dir` is the XDG data home the embedded icon is
/// installed under; `None` (or a failed icon write) yields an entry
/// without `Icon` instead of failing autostart over cosmetics.
#[cfg(target_os = "linux")]
fn apply_auto_start_linux_in(
    dir: &Path,
    data_dir: Option<&Path>,
    exe: &Path,
    enabled: bool,
) -> io::Result<()> {
    apply_auto_start_linux_in_with_restriction(dir, data_dir, exe, enabled, None)
}

#[cfg(target_os = "linux")]
fn apply_auto_start_linux_in_with_restriction(
    dir: &Path,
    data_dir: Option<&Path>,
    exe: &Path,
    enabled: bool,
    restriction: Option<&AutostartDesktopRestriction>,
) -> io::Result<()> {
    let path = dir.join(AUTOSTART_DESKTOP_FILE);
    let icon_path = data_dir.map(|d| d.join(AUTOSTART_ICON_REL_PATH));
    if !enabled {
        if let Some(icon) = &icon_path {
            let _ = std::fs::remove_file(icon);
        }
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
    }
    // The desktop entry is UTF-8, so a non-UTF-8 exe path cannot
    // be represented in `Exec`. Fail before writing anything
    // (the caller logs it) instead of registering a lossy
    // replacement-character path that silently launches nothing
    // at login. Disabling above stays possible either way.
    if exe.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("executable path is not valid UTF-8: {}", exe.display()),
        ));
    }
    let icon = icon_path.as_deref().filter(|icon| {
        icon.parent()
            .map(openrecorder_app::ensure_shared_dir)
            .transpose()
            .and_then(|_| openrecorder_engine::write_file_atomic(icon, EMBEDDED_LAUNCHER_ICON_PNG))
            .is_ok()
    });
    openrecorder_app::ensure_shared_dir(dir)?;
    // Atomic replace: a torn entry silently disables autostart.
    openrecorder_engine::write_file_atomic(
        &path,
        autostart_desktop_entry_text_with_restriction(exe, icon, restriction).as_bytes(),
    )
}

#[cfg(target_os = "linux")]
fn autostart_dir() -> Option<PathBuf> {
    // BaseDirs::config_dir honours $XDG_CONFIG_HOME, else ~/.config.
    // A relative result (relative `HOME`, no absolute XDG config
    // home) counts as missing instead of writing the entry
    // under the launch cwd, where no desktop would ever read it.
    openrecorder_engine::absolute_base_dir(
        directories::BaseDirs::new().map(|b| b.config_dir().join("autostart")),
    )
}

#[cfg(target_os = "linux")]
fn apply_auto_start_platform(enabled: bool) -> io::Result<()> {
    let dir =
        autostart_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no config dir"))?;
    let exe = std::env::current_exe()?;
    // Relative data dir counts as missing: the entry then
    // simply carries no Icon instead of installing it (and
    // pointing `Icon=` at a relative path) under the cwd.
    let data_dir = openrecorder_engine::absolute_base_dir(
        directories::BaseDirs::new().map(|b| b.data_dir().to_path_buf()),
    );
    apply_auto_start_linux_in(&dir, data_dir.as_deref(), &exe, enabled)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn apply_auto_start_platform(_enabled: bool) -> io::Result<()> {
    // No login-item mechanism wired for other platforms (documented).
    Ok(())
}

/// Heal rewrite of the autostart entry: like
/// `apply_auto_start_platform(true)`, except a Linux entry's
/// included-here `OnlyShowIn`/`NotShowIn` restriction and other
/// user configuration are carried over instead of widened or
/// stripped away (see
/// [`AutostartDesktopRestriction`]).
#[cfg(target_os = "linux")]
fn apply_auto_start_heal(restriction: Option<&AutostartDesktopRestriction>) -> io::Result<()> {
    let dir =
        autostart_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no config dir"))?;
    let exe = std::env::current_exe()?;
    // Relative data dir counts as missing: the entry then
    // simply carries no Icon instead of installing it (and
    // pointing `Icon=` at a relative path) under the cwd.
    let data_dir = openrecorder_engine::absolute_base_dir(
        directories::BaseDirs::new().map(|b| b.data_dir().to_path_buf()),
    );
    apply_auto_start_linux_in_with_restriction(&dir, data_dir.as_deref(), &exe, true, restriction)
}

#[cfg(not(target_os = "linux"))]
fn apply_auto_start_heal(_restriction: Option<&AutostartDesktopRestriction>) -> io::Result<()> {
    apply_auto_start_platform(true)
}

/// Upper bound on bytes read from an autostart entry (the Linux
/// `.desktop` file, the macOS LaunchAgent plist). Real entries are
/// a few KiB; 256 KiB is generous headroom (the same cap the
/// GTK/KDE theme-file reader uses) while keeping a huge or
/// corrupt entry from being loaded whole at launcher startup
/// (the stale-entry heal) and when Settings opens.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const AUTOSTART_ENTRY_MAX_BYTES: usize = 256 * 1024;

/// Read an autostart entry, bounded like the theme-file reader
/// in `strips.rs` but preserving `read_to_string`'s verdicts for
/// every caller: missing stays `NotFound` (not registered),
/// while non-UTF-8, a directory, a FIFO/device squatting on the
/// entry path (metadata follows symlinks without opening, so it
/// rejects those before a blocking open), and an entry past the
/// cap all read as unreadable-but-present — the probe then stays
/// on so Settings OK never deletes the entry blind, and the
/// registration reads default so the heal leaves it exactly as
/// found. An oversized entry is rejected whole rather than
/// parsed from a truncated prefix: duplicate keys are last-wins
/// (`Hidden`, `Exec`), so a key past the cap could flip the
/// verdict a prefix parse would reach.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_autostart_entry(path: &Path) -> io::Result<String> {
    use std::io::Read as _;
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "autostart entry is not a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    // One byte past the cap distinguishes "exactly cap" from
    // "oversized" without reading the rest of a huge entry (or
    // one still growing after the metadata check).
    file.take((AUTOSTART_ENTRY_MAX_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > AUTOSTART_ENTRY_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "autostart entry exceeds size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// `Settings` static ctor: `_autoStart = RunKey.GetValue(
/// "OpenMacroRecorder Hotkey Launcher", "") != ""` — the checkbox reflects
/// the actual OS registration, probed once (plus the disabled-state
/// divergence in the section comment above). `None` on platforms
/// with no equivalent so callers can fall back to the JSON store.
#[cfg(windows)]
fn auto_start_probe() -> Option<bool> {
    // GetValue(name, "") != "" — missing value or empty string
    // (just the UTF-16 NUL) -> not registered; a long value still
    // counts (`reg_query_value` sizes/retries on ERROR_MORE_DATA,
    // `run_value_present` keeps the bare-NUL/empty rule). Turned
    // off in Task Manager's Startup tab, the Run value stays but
    // Explorer will not run it, so the StartupApproved record is
    // composed in too (see the section comment).
    Some(windows_auto_start_probe_value(
        reg_query_value(RUN_KEY, AUTOSTART_LABEL).as_deref(),
        reg_query_value(STARTUP_APPROVED_RUN_KEY, AUTOSTART_LABEL).as_deref(),
    ))
}

#[cfg(target_os = "macos")]
fn auto_start_probe() -> Option<bool> {
    let plist = launch_agent_plist_path()?;
    let plist_disabled = match read_autostart_entry(&plist) {
        Ok(text) => launch_agent_plist_disabled(&text),
        // Missing plist: not registered. Unreadable-but-present:
        // don't claim disabled (OK would then delete a live entry
        // the user never unchecked), same as the Linux probe.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(false),
        Err(_) => return Some(true),
    };
    // `launchctl disable` keeps the plist and records the override
    // outside it; unknown override state (print-disabled failed)
    // is not read as disabled. No spawn when the plist itself
    // already disables the entry.
    let override_disabled = if plist_disabled {
        None
    } else {
        launchd_disabled_override()
    };
    Some(launch_agent_probe_value(plist_disabled, override_disabled))
}

/// Entry text with one leading UTF-8 BOM removed, for reading.
/// The systemd autostart generator strips a BOM at the very
/// start of the file and honours the entry (its in-group
/// `Hidden`/`OnlyShowIn` included), while GLib's keyfile parser
/// rejects such a file whole (both verified against the system
/// parsers). Reading past the BOM therefore matches the one
/// launcher that runs the entry: a disabled BOM entry probes
/// disabled instead of checked, and a stale one can heal into a
/// plain entry every desktop agrees on, restriction preserved.
/// A healthy BOM entry is still never rewritten (the heal only
/// fires on a stale/broken target or guard), so a live copy it
/// names is not stolen just to strip the BOM. Only one BOM, and
/// only at the very start: a doubled BOM or one after leading
/// spaces is rejected by systemd too and stays unrecognisable.
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_text(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Whether an XDG autostart entry's text actually autostarts.
/// Existence alone is not enough: disabling the entry in GNOME
/// Tweaks / Startup Applications keeps the file and flips
/// `X-GNOME-Autostart-enabled` to `false`, and the desktop-entry
/// spec's `Hidden=true` (or GLib's boolean spelling
/// `Hidden=1`, likewise `X-GNOME-Autostart-enabled=0`) masks
/// the entry entirely. Probing mere
/// existence showed the checkbox checked for a disabled entry, and
/// pressing OK for an unrelated change then rewrote the entry with
/// `X-GNOME-Autostart-enabled=true` — silently re-enabling an
/// autostart the user had turned off outside the app.
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_enabled(text: &str) -> bool {
    let text = autostart_entry_text(text);
    let mut in_entry = false;
    // Duplicate keys (hand-edited / sync-spliced entry): GLib's
    // keyfile parser keeps the LAST value, so the probe must too —
    // returning on the first `Hidden=true` showed disabled for an
    // entry GNOME would actually run (and vice versa).
    let mut hidden = false;
    let mut gnome_enabled = true;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            // GLib's keyfile boolean also accepts `1`/`0`
            // (verified against the system GLib), so a
            // hand-edited `Hidden=1` disables the entry on the
            // desktop and must probe disabled here too, or the
            // heal would rewrite it enabled.
            "Hidden" => hidden = value.eq_ignore_ascii_case("true") || value == "1",
            "X-GNOME-Autostart-enabled" => {
                gnome_enabled = !(value.eq_ignore_ascii_case("false") || value == "0")
            }
            _ => {}
        }
    }
    !hidden && gnome_enabled
}

#[cfg(target_os = "linux")]
fn auto_start_probe_in(dir: &Path) -> bool {
    // Checkbox reflects the real XDG autostart entry, like the
    // Run-key / LaunchAgents probes on Windows/macOS.
    match read_autostart_entry(&dir.join(AUTOSTART_DESKTOP_FILE)) {
        Ok(text) => autostart_entry_enabled(&text),
        // Missing entry: not registered. Unreadable-but-present:
        // don't claim disabled (OK would then delete a live entry
        // the user never unchecked).
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

#[cfg(target_os = "linux")]
fn auto_start_probe() -> Option<bool> {
    autostart_dir().map(|d| auto_start_probe_in(&d))
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn auto_start_probe() -> Option<bool> {
    None
}

// ---------------- AutoStart stale-entry self-heal ---------------------------
//
// Moving/renaming the launcher binary left the login entry pointing
// at the old path: autostart then silently never happened until the
// user happened to open Settings and press OK (which rewrites the
// entry with the current exe). The launcher now heals that one case
// at startup. Deliberately narrow, so startup never surprises:
// - only when the probe says autostart is on — an entry exists AND
//   was not turned off outside the app (GNOME-disabled/Hidden,
//   StartupApproved, launchctl/plist Disabled all probe false and
//   are left exactly as the user set them); a deleted entry is
//   likewise respected even if `launcher_settings.json` still says
//   true, and autostart is never turned on for a user who had it
//   off;
// - only when the registered target is an absolute path that no
//   longer exists (or is no longer an executable file), the entry
//   carries no usable program at all (Linux `Exec`
//   missing/empty/unparseable or only field codes, a Windows Run
//   value that names nothing, a LaunchAgent plist with no
//   program), or a Linux `TryExec` guard names a program that
//   is missing/not executable — absolute, or relative and found
//   executable in none of the places the desktop resolves it
//   (session working directory / home for a guard with a slash,
//   the `PATH` lookup for one without; see
//   `autostart_try_exec_candidates`) — the desktop then skips the
//   entry entirely, so it probes on yet launches nothing: such
//   an entry probes on — the user asked for autostart and never
//   turned it off — yet launches nothing at login, and nothing
//   ever repaired it short of opening Settings and pressing OK.
//   The one live-target exception: a Linux entry already naming
//   the running exe, but with a character that needs quoting
//   (`=`/`[]`/`{}`/control/reserved) left unquoted in the program
//   token — written before the writer quoted those, or by hand.
//   Some parsers reject or misread such a line and shell-presenting
//   launchers expand it, so it may launch the wrong program or
//   nothing; rewriting it only adds the quotes around the same
//   program (restriction/user configuration preserved as below),
//   and the rewritten entry is canonical, so it heals once. An
//   unquoted entry naming any other program is not this case: a
//   live other copy is never stolen to fix its quoting.
//   A target that still exists (another install copy the user may
//   run on purpose, a symlink, a dev build run once beside the
//   installed copy) is never stolen; Settings OK remains the
//   explicit way to repoint a live entry. The target probed is
//   the one the desktop launches: field codes embedded in the
//   program token expand as at login (`%f`-style codes removed,
//   `%c`/`%k` from the entry name / file location), and a token
//   embedding a code that cannot be expanded faithfully
//   (unknown name/location, embedded `%i`) is undecidable and
//   left alone rather than probed by its literal text.
//   Relative/PATH-lookup
//   targets are left alone too, as is an entry that cannot be read
//   back (it may be a disabled entry in a form we cannot parse, and
//   rewriting it would re-enable what the user turned off) —
//   including one with no recognisable `[Desktop Entry]` group
//   header, whose restriction keys no reader here can see, and
//   one with a structure no reader here can place (a
//   non-`key=value` line, a malformed header), which
//   autostarts nothing and may carry a restriction no reader
//   here can place. A leading BOM and keys before the first
//   header are not that: systemd strips/ignores them and runs
//   the entry by its in-group keys while GLib rejects the file
//   whole (both verified), so those are read as systemd reads
//   them — a healthy such entry is left exactly as found, a
//   stale one heals into a plain entry every desktop agrees
//   on, in-group restriction preserved. An
//   empty/invalid-escape `TryExec` guard is the opposite: the
//   desktop ignores it and launches the entry, so it never
//   makes the entry broken. A
//   Linux entry that is not `Type=Application`, or whose
//   `OnlyShowIn`/`NotShowIn` excludes the current desktop (or
//   restricts desktops while the current one is unknown), is a
//   deliberate configuration the rewrite would destroy, so it is
//   likewise never healed. A restriction that includes the
//   current desktop is preserved by the heal rewrite instead of
//   widened to every desktop, as are the desktop-specific
//   gating/scheduling keys (`X-KDE-autostart-condition`, phase
//   ordering, start delay, LXQt wait-for-tray) and every other
//   non-conflicting user key/group on the entry (custom
//   name/comment/icon, localised strings, categories, actions,
//   unknown `X-…` keys, and `#` comment lines (the user's
//   notes and commented-out configuration, kept commented
//   out) — see `autostart_desktop_restriction` for the exact
//   carry/drop rules); one that cannot be
//   carried over faithfully (implausible length/characters)
//   is never healed;
// - the rewrite is the Settings OK registration
//   (`apply_auto_start_platform(true)`), plus that preserved
//   restriction and user configuration, and it happens only
//   on that stale transition — a healthy entry is not rewritten on every launch
//   (no registry/plist/desktop-file churn, no prompts).

/// Pure heal decision (see the section comment): heal only an
/// enabled entry whose absolute target differs from the running exe
/// and no longer exists.
fn autostart_heal_needed(
    enabled: bool,
    registered_target: Option<&Path>,
    current_exe: &Path,
    registered_exists: bool,
) -> bool {
    enabled
        && registered_target.is_some_and(|target| {
            target.is_absolute() && target != current_exe && !registered_exists
        })
}

/// [`autostart_heal_needed`] with the launchable-target answer
/// (exists and executable) coming from a bounded probe (`None` =
/// unknown: the registered target sits
/// on a share too slow to answer within the startup budget).
/// Unknown must never heal — treating a timed-out probe as
/// "missing" would repoint a live-but-slow registration at this
/// exe, the exact steal the narrow heal exists to avoid; the next
/// launch retries. The probe is not even called when the pure
/// decision cannot heal regardless of existence (disabled, no /
/// relative target, or the target IS the running exe — probing
/// that last one synchronously could hang startup on the very
/// share this process was launched from), nor when the entry is
/// broken (no program to probe) or merely needs its program
/// token quoted (the target is the running exe itself; see the
/// section comment). A broken or unquoted entry behind a
/// disabled probe still never heals: turning autostart off
/// outside the app is respected whatever state the entry is in.
fn autostart_heal_needed_probed(
    enabled: bool,
    registered_target: Option<&Path>,
    exec_broken: bool,
    exec_needs_quoting: bool,
    current_exe: &Path,
    probe_exists: impl FnOnce(&Path) -> Option<bool>,
) -> bool {
    if !enabled {
        return false;
    }
    // No usable program in an enabled entry, or the running exe
    // named with a character that needs quoting left unquoted:
    // rewrite it. There is no target whose existence could argue
    // otherwise, so the bounded probe is not called.
    if exec_broken || exec_needs_quoting {
        return true;
    }
    let Some(target) = registered_target else {
        return false;
    };
    if !target.is_absolute() || target == current_exe {
        return false;
    }
    // Only a definite "gone" heals; unknown counts as exists.
    autostart_heal_needed(
        enabled,
        Some(target),
        current_exe,
        probe_exists(target) != Some(false),
    )
}

/// Executable a Windows Run value launches: the quoted path (args
/// after the closing quote are not part of it), or for a legacy
/// unquoted value everything up to and including `.exe` when args
/// follow, else the whole value (our own legacy values were the
/// bare path, spaces included).
#[cfg(any(windows, test))]
fn windows_run_target(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('"') {
        let end = rest.find('"')?;
        let target = &rest[..end];
        return (!target.is_empty()).then(|| PathBuf::from(target));
    }
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if let Some(pos) = lower.find(".exe ") {
        return Some(PathBuf::from(&value[..pos + 4]));
    }
    Some(PathBuf::from(value))
}

/// `<string>` value at the start of `rest` in a LaunchAgent
/// plist, with XML text entities undone (`&amp;` last, mirroring
/// the writer). The string must be the value itself: scanning
/// past it would read a later key's string (e.g.
/// `WorkingDirectory`) as the program of an entry naming none.
#[cfg(any(target_os = "macos", test))]
fn launch_agent_string_value(rest: &str) -> Option<PathBuf> {
    let target = rest
        .trim_start()
        .strip_prefix("<string>")?
        .split("</string>")
        .next()?;
    let target = target
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    (!target.is_empty()).then(|| PathBuf::from(target))
}

/// Program a LaunchAgent plist launches: the first
/// `ProgramArguments` string (what our writer emits), or the
/// `Program` key launchd accepts instead — a hand-edited plist
/// using `Program` autostarts fine and must not read as broken.
#[cfg(any(target_os = "macos", test))]
fn launch_agent_program_target(text: &str) -> Option<PathBuf> {
    let arguments = text
        .split("<key>ProgramArguments</key>")
        .nth(1)
        .and_then(|rest| rest.trim_start().strip_prefix("<array>"))
        .and_then(launch_agent_string_value);
    let program = text
        .split("<key>Program</key>")
        .nth(1)
        .and_then(launch_agent_string_value);
    arguments.or(program)
}

/// Raw value of `key` in an XDG autostart entry's
/// `[Desktop Entry]` group (last key wins, like the probe's
/// duplicate-key handling; a key parked in a `[Desktop Action]`
/// section does not autostart anything).
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_value(text: &str, key: &str) -> Option<String> {
    let mut in_entry = false;
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((k, value)) = line.split_once('=') {
            if k.trim() == key {
                found = Some(value.trim().to_string());
            }
        }
    }
    found
}

/// Raw `Exec` value of an XDG autostart entry.
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_exec_value(text: &str) -> Option<String> {
    autostart_entry_value(text, "Exec")
}

/// Desktop-entry *string* value unescaping (keyfile layer only:
/// `\\`, `\n`, `\t`, `\r`, `\s`; any other escape is invalid in
/// the file and makes the desktop reject the entry, so it yields
/// `None` rather than a guessed value). Used for `TryExec`, which
/// is a plain path string — unlike `Exec` it has no quoting or
/// argument layer, so spaces and quotes stay literal.
#[cfg(any(target_os = "linux", test))]
fn desktop_string_unescape(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            's' => out.push(' '),
            _ => return None,
        }
    }
    Some(out)
}

/// Tokens of an XDG `Exec` value (the first is the executable
/// it launches):
/// undoing both escape layers in order — first the keyfile
/// string escapes (`\\`, `\n`, `\t`, `\r`, `\s`; any other
/// escape is invalid in the file and makes the desktop reject
/// the entry, so it yields `None` rather than a guessed
/// target), then the Exec quoting rule: whitespace separates
/// arguments, double quotes group (quoted and unquoted parts
/// of one argument join), and inside quotes a backslash
/// escapes only `"`, backtick, `$` and `\` — before any other
/// character both stay literal, which is why a literal
/// backslash in a quoted argument is four backslashes in the
/// file. Outside quotes a backslash stays literal too.
/// `%%` is left raw here and collapses back to `%` in
/// [`autostart_exec_target`]. Each character keeps whether it
/// was quoted: field codes must not be used inside a quoted
/// argument, so a quoted code (`"%f"`, or one split across the
/// quote boundary) is literal program text, not a field code
/// to expand or to classify the entry by.
#[cfg(any(target_os = "linux", test))]
fn autostart_exec_tokens(value: &str) -> Option<Vec<Vec<(char, bool)>>> {
    // Keyfile unescape (strict, like the desktop's parser).
    let unescaped = desktop_string_unescape(value)?;
    // Exec tokens, still carrying `%%` (collapsed by the caller
    // for the target, kept raw so a literal `%%f` program is not
    // mistaken for the `%f` field code).
    let mut tokens = Vec::new();
    let mut token: Vec<(char, bool)> = Vec::new();
    let mut in_quotes = false;
    let mut started = false;
    let mut chars = unescaped.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            '\\' if in_quotes => {
                started = true;
                match chars.next() {
                    Some(next @ ('"' | '`' | '$' | '\\')) => token.push((next, true)),
                    Some(next) => {
                        token.push(('\\', true));
                        token.push((next, true));
                    }
                    None => return None,
                }
            }
            ' ' | '\t' | '\n' | '\r' if !in_quotes => {
                if started {
                    tokens.push(std::mem::take(&mut token));
                    started = false;
                }
            }
            c => {
                started = true;
                token.push((c, in_quotes));
            }
        }
    }
    if in_quotes {
        return None; // unterminated quote: don't guess
    }
    if started {
        tokens.push(token);
    }
    Some(tokens)
}

/// Whether one token is nothing but wholly unquoted field
/// codes (`%f`, `%u%i`, …; an empty quoted part joined onto it
/// adds no characters, so `""%f` and `%f""` count too).
#[cfg(any(target_os = "linux", test))]
fn autostart_token_field_codes_only(token: &[(char, bool)]) -> bool {
    let mut chars = token.iter();
    let mut pairs = 0;
    loop {
        match chars.next() {
            None => break pairs > 0,
            Some(&('%', false)) => match chars.next() {
                Some(&(c, false)) if c.is_ascii_alphabetic() => pairs += 1,
                _ => break false,
            },
            Some(_) => break false,
        }
    }
}

/// Values the `%c`/`%k` field codes expand from when they are
/// embedded in the program token: the entry's `Name` as the
/// session locale selects it (see [`autostart_entry_name`]) and
/// the desktop file's own location. Either may be unknown — no
/// `Name` the locale selects, or a caller may not know where
/// the entry lives — in which case a token embedding the code
/// is undecidable rather than guessed.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct AutostartExecExpansion<'a> {
    name: Option<&'a str>,
    location: Option<&'a Path>,
}

/// What an `Exec` value's program token resolves to.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
enum AutostartExecTarget {
    /// The program the desktop launches (field codes embedded
    /// in the token expanded as at login).
    Program(PathBuf),
    /// No program at all: missing/empty/unparseable `Exec`, or
    /// expansion leaves nothing. The entry launches nothing.
    NoProgram,
    /// A program token embedding a code this reader cannot
    /// expand faithfully (`%c`/`%k` without a known name or
    /// location, or `%i`, which expands to two arguments and
    /// is only meaningful standing alone, never embedded in
    /// the program name). Undecidable: the entry may launch
    /// fine, so it must never be probed by its literal text
    /// and healed away as stale or broken.
    Unknown,
}

#[cfg(any(target_os = "linux", test))]
impl AutostartExecTarget {
    #[cfg(test)]
    fn program(self) -> Option<PathBuf> {
        match self {
            AutostartExecTarget::Program(path) => Some(path),
            _ => None,
        }
    }
}

/// One locale name in
/// `lang[_FIELD][_FIELD][.ENCODING][@MODIFIER]` form, split for
/// matching. The encoding is reported separately: the
/// desktop-entry matching rules strip it from the session
/// locale, but a `Name[…]` key carrying one is not the same
/// key as its stripped form (see [`autostart_entry_name`]).
/// The fields are the country (`vi_VN`) or a script and country (`zh_Hans_CN`,
/// `sr_Latn_RS`) or a country and variant (`de_DE_1996`); a
/// lone four-letter field is a script (`zh_Hans`). `None` for
/// anything outside that form (more fields, empty parts, stray
/// characters) — such a name cannot be matched faithfully, so
/// the caller declines rather than guesses.
#[cfg(any(target_os = "linux", test))]
fn autostart_locale_parts(
    locale: &str,
) -> Option<(&str, Option<&str>, Option<&str>, Option<&str>, Option<&str>)> {
    let (base, modifier) = match locale.split_once('@') {
        Some((base, modifier)) => {
            if modifier.is_empty()
                || !modifier
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return None;
            }
            (base, Some(modifier))
        }
        None => (locale, None),
    };
    let (base, encoding) = match base.split_once('.') {
        Some((base, encoding)) => {
            if encoding.is_empty()
                || !encoding
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return None;
            }
            (base, Some(encoding))
        }
        None => (base, None),
    };
    let mut fields = base.split('_');
    let lang = fields.next()?;
    let field1 = fields.next();
    let field2 = fields.next();
    if fields.next().is_some() {
        return None;
    }
    for field in [field1, field2].into_iter().flatten() {
        if field.is_empty() || !field.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
    }
    if lang.is_empty() || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some((lang, field1, field2, modifier, encoding))
}

/// The `Name[LOCALE]` fallback chains desktops are known to
/// select from, most specific first. They disagree in places —
/// the desktop-entry specification tries the country before
/// the modifier and has no script field, GLib's language list
/// (what GNOME/Xfce sessions select from) tries the modifier
/// before the country, goes straight from a script locale's
/// full form to the bare language, and always ends in `C`,
/// while KDE selects from a single normalised locale (the
/// exact `lang_COUNTRY` form, else the bare language; see
/// [`autostart_kde_locale_candidates`]) — so `%c` only expands
/// when every chain selects the same value; a disagreement is
/// undecidable, never guessed, because probing a name the
/// launching desktop would not use could heal a working entry
/// away. `kde_maybe` and the `kde_maybe_*` fields cover the
/// KDE forms this reader cannot pin exactly (a bare language's
/// default country, a script-bearing normalised name, the
/// `Name[C…]` keys an `en_US` KDE locale also keeps, a
/// three-letter language's canonical form): a differing value
/// on a key KDE might select instead likewise declines, which
/// only ever costs a missed heal.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default, PartialEq, Eq)]
struct AutostartLocaleCandidates {
    spec: Vec<String>,
    glib: Vec<String>,
    kde: Vec<String>,
    /// Extra exact-locale forms KDE's normalisation might
    /// produce (script-bearing names, legacy language aliases).
    kde_maybe: Vec<String>,
    /// Languages whose `lang_COUNTRY` / `lang_Script_COUNTRY`
    /// key might be KDE's exact locale (the source locale
    /// carried no country, so the default country is KDE's
    /// choice, not one this reader can reproduce).
    kde_maybe_country_of: Vec<String>,
    /// Languages whose `lang_Script_COUNTRY` key might be
    /// KDE's exact locale (the source carried a script but no
    /// country, so a plain `lang_COUNTRY` key is not it).
    kde_maybe_script_country_of: Vec<String>,
    /// KDE's locale is `en_US`, which also keeps `Name[C…]`
    /// keys beside the `en` ones, in file order.
    kde_maybe_c_prefix: bool,
    /// KDE's selection cannot be modelled at all (an
    /// unparseable base locale, a three-letter language whose
    /// canonical form may differ): any differing localised
    /// value, or a selection other than the unlocalised
    /// `Name`, declines.
    kde_uncertain: bool,
}

/// `Name[LOCALE]` postfixes to try for one locale under the
/// spec and GLib chains (see [`AutostartLocaleCandidates`]).
/// The parts the locale does not carry are simply not tried —
/// a locale without a modifier never matches a key with one,
/// and likewise for the fields. The spec chain extends to
/// script locales as full form, script, country, language
/// (`zh_Hans_CN` → `zh_Hans`, `zh_CN`, `zh`); the GLib chain
/// for the same locale is the full form then the language
/// only, with the modifier tried right after the full form.
#[cfg(any(target_os = "linux", test))]
fn autostart_locale_candidates_for(locale: &str) -> Option<AutostartLocaleCandidates> {
    let (lang, field1, field2, modifier, _encoding) = autostart_locale_parts(locale)?;
    let mut full = lang.to_string();
    for field in [field1, field2].into_iter().flatten() {
        full.push('_');
        full.push_str(field);
    }
    let has_fields = field1.is_some();
    let mut spec = Vec::new();
    if has_fields {
        if let Some(modifier) = modifier {
            spec.push(format!("{full}@{modifier}"));
        }
        spec.push(full.clone());
        if let (Some(field1), Some(field2)) = (field1, field2) {
            // Script then country; a country/variant pair only
            // falls back through the country.
            spec.push(format!("{lang}_{field1}"));
            if field1.len() == 4 && field1.chars().all(|c| c.is_ascii_alphabetic()) {
                spec.push(format!("{lang}_{field2}"));
            }
        }
    }
    if let Some(modifier) = modifier {
        spec.push(format!("{lang}@{modifier}"));
    }
    spec.push(lang.to_string());
    let mut glib = Vec::new();
    if let Some(modifier) = modifier {
        glib.push(format!("{full}@{modifier}"));
        if has_fields {
            glib.push(format!("{lang}@{modifier}"));
        }
    }
    if has_fields {
        glib.push(full);
    }
    glib.push(lang.to_string());
    glib.dedup();
    Some(AutostartLocaleCandidates {
        spec,
        glib,
        ..Default::default()
    })
}

/// Script a glibc `@modifier` names, in the title-case form a
/// normalised locale name carries (`sr@latin` → `Latn`).
/// Modifiers that name no script (`@euro`, `@valencia`, …)
/// return `None`: normalisation drops them.
#[cfg(any(target_os = "linux", test))]
fn autostart_modifier_script(modifier: &str) -> Option<&'static str> {
    match modifier.to_ascii_lowercase().as_str() {
        "latin" => Some("Latn"),
        "cyrillic" => Some("Cyrl"),
        "devanagari" => Some("Deva"),
        "arabic" => Some("Arab"),
        "hans" => Some("Hans"),
        "hant" => Some("Hant"),
        _ => None,
    }
}

/// One locale split for the KDE chain: canonical language
/// (lowercase), script (title-case, from a script field or a
/// script modifier) and country (uppercase), each when the
/// locale carries it. A country/variant pair keeps the
/// country; the variant is dropped, as normalisation drops it.
#[cfg(any(target_os = "linux", test))]
fn autostart_locale_canonical_parts(
    locale: &str,
) -> Option<(String, Option<String>, Option<String>)> {
    let (lang, field1, field2, modifier, _encoding) = autostart_locale_parts(locale)?;
    let is_script =
        |field: &str| field.len() == 4 && field.chars().all(|c| c.is_ascii_alphabetic());
    let (script, country) = match (field1, field2) {
        (Some(field1), Some(field2)) if is_script(field1) => (Some(field1), Some(field2)),
        (Some(field1), _) if is_script(field1) => (Some(field1), None),
        (Some(field1), _) => (None, Some(field1)),
        _ => (None, None),
    };
    let script = script
        .map(|script| {
            let mut script = script.to_ascii_lowercase();
            script[..1].make_ascii_uppercase();
            script
        })
        .or_else(|| {
            modifier
                .and_then(autostart_modifier_script)
                .map(str::to_string)
        });
    Some((
        lang.to_ascii_lowercase(),
        script,
        country.map(|country| country.to_ascii_uppercase()),
    ))
}

/// The KDE chain for one source locale, in the
/// [`AutostartLocaleCandidates`] `kde*` fields. KDE reads a
/// localised key only for its single normalised locale name
/// (`lang_COUNTRY`, case-canonicalised, encoding/modifier/
/// variant dropped, a script kept only in the script-bearing
/// form covered by `kde_maybe`) or the bare language — never
/// a `@modifier` or script-only key, and never a later
/// `LANGUAGE` entry. A source without a country normalises
/// to a default country this reader does not reproduce, so
/// the chain is the bare language and the country forms are
/// `kde_maybe_*` instead.
#[cfg(any(target_os = "linux", test))]
fn autostart_kde_chain_for(source: &str) -> AutostartLocaleCandidates {
    let mut out = AutostartLocaleCandidates::default();
    let Some((lang, script, country)) = autostart_locale_canonical_parts(source) else {
        out.kde.push("C".to_string());
        out.kde_uncertain = true;
        return out;
    };
    if lang == "c" || lang == "posix" {
        out.kde.push("C".to_string());
        return out;
    }
    // Legacy language codes normalise to their modern form.
    let alias = match lang.as_str() {
        "iw" => Some("he"),
        "in" => Some("id"),
        "ji" => Some("yi"),
        _ => None,
    };
    if lang.len() == 3 {
        // A three-letter language may canonicalise to a
        // two-letter form this reader does not reproduce.
        out.kde_uncertain = true;
    }
    match country {
        Some(country) => {
            let name = format!("{lang}_{country}");
            out.kde_maybe_c_prefix = name == "en_US";
            if let Some(script) = &script {
                out.kde_maybe.push(format!("{lang}_{script}_{country}"));
            }
            if let Some(alias) = alias {
                out.kde_maybe.push(format!("{alias}_{country}"));
                out.kde_maybe.push(alias.to_string());
            }
            out.kde.push(name);
            out.kde.push(lang);
        }
        None => {
            out.kde_maybe_c_prefix = lang == "en";
            if script.is_some() {
                out.kde_maybe_script_country_of.push(lang.clone());
            } else {
                out.kde_maybe_country_of.push(lang.clone());
            }
            if let Some(alias) = alias {
                out.kde_maybe_country_of.push(alias.to_string());
                out.kde_maybe.push(alias.to_string());
            }
            out.kde.push(lang);
        }
    }
    out
}

/// Whether a `LANGUAGE` first entry contradicts the base
/// locale (a different language, script or country), in
/// which case KDE's single locale comes from that entry;
/// an entry that merely refines the base (`fr` beside
/// `fr_FR`) leaves the base in charge, country included.
#[cfg(any(target_os = "linux", test))]
fn autostart_locale_contradicts(entry: &str, base: &str) -> bool {
    let (Some(entry), Some(base)) = (
        autostart_locale_canonical_parts(entry),
        autostart_locale_canonical_parts(base),
    ) else {
        return false;
    };
    entry.0 != base.0
        || (entry.1.is_some() && entry.1 != base.1)
        || (entry.2.is_some() && entry.2 != base.2)
}

/// KDE's single-locale chain from the locale environment.
/// The base locale is the first non-empty of `LC_ALL`,
/// `LC_MESSAGES`, `LANG`; an absent, `C` or `POSIX` base
/// selects the `C` locale and `LANGUAGE` is not consulted
/// at all. Otherwise only the first `LANGUAGE` entry can
/// take over, and only when it contradicts the base — an
/// empty first entry (`LANGUAGE=:vi`) or a bare language
/// refining the base (`LANGUAGE=fr`, `LANG=fr_FR`) leaves
/// the base, country and all, as KDE's locale, however the
/// spec/GLib chains read the same environment. (Plasma
/// exports `LANG`/`LANGUAGE` from its locale settings at
/// login, so the environment is the session's locale; the
/// settings file itself is not read — it would override a
/// deliberately different session environment and applies
/// only from the next login anyway.)
#[cfg(any(target_os = "linux", test))]
fn autostart_kde_locale_candidates(
    language: Option<&str>,
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> AutostartLocaleCandidates {
    let base = [lc_all, lc_messages, lang]
        .into_iter()
        .flatten()
        .find(|locale| !locale.is_empty());
    let Some(base) = base.filter(|base| *base != "C" && *base != "POSIX") else {
        return autostart_kde_chain_for("C");
    };
    let first = language.map(|language| language.split(':').next().unwrap_or(""));
    // A base that is only `C`/`POSIX` once its encoding is
    // stripped (`C.UTF-8`) is not the exact `C` above: KDE
    // may take the first `LANGUAGE` entry instead, so both
    // selections stay possible and a differing one declines.
    if autostart_locale_canonical_parts(base)
        .is_some_and(|(lang, _, _)| lang == "c" || lang == "posix")
    {
        let mut out = autostart_kde_chain_for("C");
        if let Some(first) = first.filter(|first| !first.is_empty()) {
            let entry = autostart_kde_chain_for(first);
            out.kde_maybe.extend(entry.kde);
            out.kde_maybe.extend(entry.kde_maybe);
            out.kde_maybe_country_of = entry.kde_maybe_country_of;
            out.kde_maybe_script_country_of = entry.kde_maybe_script_country_of;
            out.kde_maybe_c_prefix = entry.kde_maybe_c_prefix;
            out.kde_uncertain = entry.kde_uncertain;
        }
        return out;
    }
    match first {
        Some(first) if !first.is_empty() && autostart_locale_contradicts(first, base) => {
            autostart_kde_chain_for(first)
        }
        _ => autostart_kde_chain_for(base),
    }
}

/// Ordered `Name[LOCALE]` postfixes the session locale selects
/// from under each chain, from the locale environment values
/// (injected so tests never read the real environment).
/// `LANGUAGE` is a colon-separated priority list and wins
/// outright for the spec/GLib chains: each entry is tried
/// with its full fallback chain before the next, and when
/// none of them matches the unlocalised `Name` is used — the
/// `LC_*`/`LANG` language is not consulted as a further
/// fallback. Without `LANGUAGE`, the first non-empty of
/// `LC_ALL`, `LC_MESSAGES`, `LANG` is the locale (empty
/// values count as unset). The GLib chain always ends in
/// `C`, even with no locale at all, so a `Name[C]` beside a
/// different unlocalised `Name` is a chain disagreement (see
/// [`AutostartLocaleCandidates`]) rather than silently the
/// unlocalised value. The KDE chain is the single locale of
/// [`autostart_kde_locale_candidates`]. `None` when a value
/// that decides the spec/GLib selection is not a locale name
/// this reader can match faithfully.
#[cfg(any(target_os = "linux", test))]
fn autostart_locale_candidates(
    language: Option<&str>,
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> Option<AutostartLocaleCandidates> {
    let mut candidates = AutostartLocaleCandidates::default();
    let mut push = |locale: &str| -> Option<()> {
        let chains = autostart_locale_candidates_for(locale)?;
        for candidate in chains.spec {
            if !candidates.spec.contains(&candidate) {
                candidates.spec.push(candidate);
            }
        }
        for candidate in chains.glib {
            if !candidates.glib.contains(&candidate) {
                candidates.glib.push(candidate);
            }
        }
        Some(())
    };
    let mut listed = false;
    if let Some(language) = language {
        for locale in language.split(':').filter(|locale| !locale.is_empty()) {
            listed = true;
            push(locale)?;
        }
    }
    if !listed {
        if let Some(locale) = [lc_all, lc_messages, lang]
            .into_iter()
            .flatten()
            .find(|locale| !locale.is_empty())
        {
            push(locale)?;
        }
    }
    if !candidates.glib.iter().any(|candidate| candidate == "C") {
        candidates.glib.push("C".to_string());
    }
    let kde = autostart_kde_locale_candidates(language, lc_all, lc_messages, lang);
    candidates.kde = kde.kde;
    candidates.kde_maybe = kde.kde_maybe;
    candidates.kde_maybe_country_of = kde.kde_maybe_country_of;
    candidates.kde_maybe_script_country_of = kde.kde_maybe_script_country_of;
    candidates.kde_maybe_c_prefix = kde.kde_maybe_c_prefix;
    candidates.kde_uncertain = kde.kde_uncertain;
    Some(candidates)
}

/// Whether a localised key's locale is one KDE might select
/// instead of its modelled chain (see
/// [`AutostartLocaleCandidates`]): an extra exact form, a
/// country/script-country form of a language whose default
/// country is KDE's choice, or a `C…` key under `en_US`.
#[cfg(any(target_os = "linux", test))]
fn autostart_kde_maybe_key(candidates: &AutostartLocaleCandidates, locale: &str) -> bool {
    if candidates.kde_maybe.iter().any(|maybe| maybe == locale) {
        return true;
    }
    if candidates.kde_maybe_c_prefix && locale.starts_with('C') {
        return true;
    }
    let country_form = |langs: &[String], script_country_only: bool| {
        langs.iter().any(|lang| {
            let Some(rest) = locale
                .strip_prefix(lang.as_str())
                .and_then(|rest| rest.strip_prefix('_'))
            else {
                return false;
            };
            let fields: Vec<&str> = rest.split('_').collect();
            match fields.as_slice() {
                // `lang_COUNTRY`: a two-letter or three-digit
                // country, not a script-only `lang_Script`.
                [country] => {
                    !script_country_only
                        && ((country.len() == 2
                            && country.chars().all(|c| c.is_ascii_alphabetic()))
                            || (country.len() == 3 && country.chars().all(|c| c.is_ascii_digit())))
                }
                // `lang_Script_COUNTRY`.
                [script, country] => {
                    script.len() == 4
                        && script.chars().all(|c| c.is_ascii_alphabetic())
                        && ((country.len() == 2
                            && country.chars().all(|c| c.is_ascii_alphabetic()))
                            || (country.len() == 3 && country.chars().all(|c| c.is_ascii_digit())))
                }
                _ => false,
            }
        })
    };
    country_form(&candidates.kde_maybe_country_of, false)
        || country_form(&candidates.kde_maybe_script_country_of, true)
}

/// The entry's `Name` for `%c` expansion, keyfile-unescaped:
/// `%c` is the *translated* name, so a localised
/// `Name[LOCALE]` matching `candidates` (see
/// [`autostart_locale_candidates`]) wins over the unlocalised
/// `Name`, which is the fallback when no localisation matches
/// — including an entry carrying only `Name[LOCALE]` keys,
/// which expands when one matches and declines when none
/// does. `None` when the selected name is
/// missing/empty/unparseable, when the locale selection itself
/// is undecidable (`candidates` is `None`) while localised
/// keys are present, when the spec, GLib and KDE fallback
/// chains select different values (see
/// [`AutostartLocaleCandidates`]), or when a `Name[…]` key is
/// not in `Name[lang[_FIELD][_FIELD][.ENCODING][@MODIFIER]]`
/// form (which
/// localisation the desktop would pick for it cannot be
/// reproduced, so a token embedding `%c` declines instead of
/// probing a guessed program path). Last key wins per exact
/// key, like the probe's duplicate-key handling. A key
/// carrying an encoding (`Name[vi.UTF-8]`) is a distinct key,
/// not `Name[vi]`: GLib selects it only when the session
/// encoding matches it exactly (probed against GLib 2.80:
/// `vi_VN.UTF-8` selects it, `vi_VN`, `vi_VN.utf8` and
/// `vi_VN.ISO8859-1` fall back past it), while the
/// specification's key form has no encoding at all — so when
/// such a key's stripped form is one any chain would try
/// and its value differs from the value every chain selects
/// without it, which name the launching desktop expands is
/// undecidable and the entry declines. An encoding key no
/// chain tries, or one carrying the selected value, changes
/// nothing and does not block the expansion.
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_name(
    text: &str,
    candidates: Option<&AutostartLocaleCandidates>,
) -> Option<String> {
    let mut in_entry = false;
    let mut name = None;
    // (stripped locale, encoding, value); an encoding key is
    // a distinct key from its stripped form (see above).
    let mut localised: Vec<(String, Option<String>, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((k, value)) = line.split_once('=') {
            let k = k.trim();
            if k == "Name" {
                name = Some(value.trim().to_string());
            } else if let Some(locale) = k.strip_prefix("Name[") {
                let locale = locale.strip_suffix(']')?;
                let (lang, field1, field2, modifier, encoding) = autostart_locale_parts(locale)?;
                let mut key = lang.to_string();
                for field in [field1, field2].into_iter().flatten() {
                    key.push('_');
                    key.push_str(field);
                }
                if let Some(modifier) = modifier {
                    key.push('@');
                    key.push_str(modifier);
                }
                let value = value.trim().to_string();
                let encoding = encoding.map(str::to_string);
                match localised
                    .iter_mut()
                    .find(|(known, known_encoding, _)| *known == key && *known_encoding == encoding)
                {
                    Some((_, _, known)) => *known = value,
                    None => localised.push((key, encoding, value)),
                }
            }
        }
    }
    if localised.is_empty() {
        return desktop_string_unescape(&name?).filter(|name| !name.is_empty());
    }
    let candidates = candidates?;
    // The raw value each chain selects: its first matching
    // localisation, else the unlocalised `Name`. Every chain
    // must land on the same value for the expansion to be the
    // one the launching desktop performs.
    let select = |chain: &[String]| -> Option<&str> {
        chain
            .iter()
            .find_map(|candidate| {
                localised
                    .iter()
                    .find(|(locale, encoding, _)| locale == candidate && encoding.is_none())
                    .map(|(_, _, value)| value.as_str())
            })
            .or(name.as_deref())
    };
    let selected = select(&candidates.spec);
    if selected != select(&candidates.glib) || selected != select(&candidates.kde) {
        return None;
    }
    // A key KDE might select instead of its modelled chain
    // (see `autostart_kde_maybe_key`), or any localised key
    // when KDE's selection cannot be modelled, likewise
    // declines unless it carries the agreed value; an
    // unmodelled KDE selection might also land on the
    // unlocalised `Name` itself.
    if candidates.kde_uncertain && selected != name.as_deref() {
        return None;
    }
    let kde_maybe_disagrees = localised.iter().any(|(locale, encoding, value)| {
        encoding.is_none()
            && (candidates.kde_uncertain || autostart_kde_maybe_key(candidates, locale))
            && Some(value.as_str()) != selected
    });
    if kde_maybe_disagrees {
        return None;
    }
    // An encoding-bearing key any chain would try in
    // stripped form may be the one the launching desktop
    // selects instead (see above); only a value identical to
    // the agreed selection leaves the expansion decidable.
    let encoding_disagrees = localised.iter().any(|(locale, encoding, value)| {
        encoding.is_some()
            && (candidates.spec.contains(locale)
                || candidates.glib.contains(locale)
                || candidates.kde.contains(locale)
                || autostart_kde_maybe_key(candidates, locale))
            && Some(value.as_str()) != selected
    });
    if encoding_disagrees {
        return None;
    }
    desktop_string_unescape(selected?).filter(|name| !name.is_empty())
}

#[cfg(any(target_os = "linux", test))]
fn autostart_exec_target(value: &str, expansion: &AutostartExecExpansion) -> AutostartExecTarget {
    let Some(token) = autostart_exec_tokens(value).and_then(|tokens| tokens.into_iter().next())
    else {
        return AutostartExecTarget::NoProgram;
    };
    // A program token that is only field codes keeps its literal
    // text: beside a real program (`Exec=%f /opt/launcher`) some
    // desktops drop the code and launch the program, so the
    // entry is left alone rather than healed as broken (the
    // all-tokens case is classified broken separately). That
    // includes a lone `%c`/`%k`/`%i`: standing alone it is not
    // a program name to expand into.
    if autostart_token_field_codes_only(&token) {
        let target: String = token.iter().map(|&(c, _)| c).collect();
        return AutostartExecTarget::Program(PathBuf::from(target));
    }
    // Otherwise expand the token the way the desktop does at
    // login, where there is no file or URL to hand over: an
    // unquoted file/URI code embedded in the program token
    // (`"/opt/My Apps/launcher"%f`, `--opt=%u` as an argument
    // shape) and the deprecated codes are removed, so the
    // existence probe sees the program that actually launches
    // instead of a literal `%f` suffix that never exists and
    // would heal a working entry away. An unquoted `%c`/`%k`
    // embedded in the token expands to the entry's name / the
    // desktop file's location for the same reason
    // (`Exec=/opt/%c/run`, `Exec=%k-helper` launch the expanded
    // path, not a literal `%c`/`%k` one); when that value is
    // unknown the token is undecidable. An embedded `%i` is
    // likewise undecidable: it expands to two arguments
    // (`--icon` plus the icon), so inside a program name it
    // has no faithful single-path reading. `%%` is the
    // literal-percent escape and collapses quoted or not (our
    // writer doubles `%` before quoting), even split across the
    // quote boundary. A quoted or split code (`--opt="%f"`,
    // `pre"%f"post`, `"/opt/%c/run"`) stays literal text, as do
    // unknown codes, whose expansion must not be invented.
    let mut target = String::new();
    let mut index = 0;
    while index < token.len() {
        let (c, quoted) = token[index];
        if c != '%' {
            target.push(c);
            index += 1;
            continue;
        }
        let Some(&(code, code_quoted)) = token.get(index + 1) else {
            target.push('%');
            break;
        };
        index += 2;
        if code == '%' {
            target.push('%');
        } else if !quoted && !code_quoted {
            match code {
                'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm' => {
                    // Removed at login: no file/URL argument, and
                    // the deprecated codes are dropped by
                    // definition.
                }
                'c' => match expansion.name {
                    Some(name) => target.push_str(name),
                    None => return AutostartExecTarget::Unknown,
                },
                'k' => match expansion.location.and_then(Path::to_str) {
                    Some(location) => target.push_str(location),
                    None => return AutostartExecTarget::Unknown,
                },
                'i' => return AutostartExecTarget::Unknown,
                _ => {
                    target.push('%');
                    target.push(code);
                }
            }
        } else {
            target.push('%');
            target.push(code);
        }
    }
    if target.is_empty() {
        AutostartExecTarget::NoProgram
    } else {
        AutostartExecTarget::Program(PathBuf::from(target))
    }
}

/// Whether an `Exec` value names no program at all because every
/// token is only field codes (`%f`, `%u`, `%i`, `%c`, `%k`, the
/// deprecated `%d`/`%D`/`%n`/`%N`/`%v`/`%m`, …): at login there
/// is no file/URL/icon argument to expand, so the desktop has
/// nothing to launch, yet the entry probes on. A field code
/// beside a real program (`Exec=/usr/bin/launcher %f`, or even
/// `Exec=%f /usr/bin/launcher`, which some desktops expand by
/// dropping the code) is not this case and is left alone, as is
/// `%%`, the literal-percent program our writer emits for a `%`
/// in a path. A code inside a quoted argument is not a field
/// code at all — `Exec="%f"` names a literal program `%f`, and
/// the quoted half of a mixed token (`"%f"%u`, `%"f"`) likewise
/// survives expansion — so only a token whose every code is
/// wholly unquoted counts here.
#[cfg(any(target_os = "linux", test))]
fn autostart_exec_field_code_only(value: &str) -> bool {
    let Some(tokens) = autostart_exec_tokens(value) else {
        return false;
    };
    !tokens.is_empty()
        && tokens
            .iter()
            .all(|token| autostart_token_field_codes_only(token))
}

/// Whether an `Exec` value's program token carries a character
/// that needs quoting (see [`autostart_exec_char_needs_quoting`])
/// outside quotes — including a partly-quoted token such as
/// `"/opt/app"[1]/launcher`. Arguments after the program do not
/// count: an unquoted `=` in an argument (`--opt=1`, a field
/// code) is ordinary, and only the program token is what a
/// parser or shell-presenting launcher can misread or expand.
#[cfg(any(target_os = "linux", test))]
fn autostart_exec_program_needs_quoting(value: &str) -> bool {
    autostart_exec_tokens(value)
        .and_then(|tokens| tokens.into_iter().next())
        .is_some_and(|token| {
            token
                .iter()
                .any(|&(c, quoted)| !quoted && autostart_exec_char_needs_quoting(c))
        })
}

/// What the current OS autostart entry launches. `exec_broken`
/// marks an entry that is present and readable yet names no
/// usable program (missing/empty/unparseable `Exec`, a Run value
/// naming nothing, a plist with no program): it probes on but
/// launches nothing at login, so the heal rewrites it. An absent
/// or unreadable entry is never `exec_broken` — unreadable may be
/// a user-disabled entry in a form we cannot parse, and rewriting
/// it would re-enable what the user turned off.
#[derive(Debug, Default, PartialEq, Eq)]
struct AutostartRegistration {
    target: Option<PathBuf>,
    exec_broken: bool,
    /// Linux entry naming the running exe with a character that
    /// needs quoting left unquoted in the program token (see
    /// [`autostart_exec_program_needs_quoting`]): the heal
    /// rewrites it in the writer's quoted form, same program.
    /// Never set for any other target — a live other copy is
    /// not stolen to fix its quoting — nor for a disabled,
    /// non-`Application`, desktop-excluded or unreadable entry,
    /// which classify as the default registration before `Exec`
    /// is read.
    exec_needs_quoting: bool,
    /// Linux `TryExec` guard program, when the entry carries one:
    /// the desktop skips the entry unless this program exists and
    /// is executable, so a stale absolute guard silently disables
    /// an otherwise healthy entry (see
    /// [`autostart_try_exec_heal_needed`]).
    try_exec: Option<PathBuf>,
    /// Linux `OnlyShowIn`/`NotShowIn` restriction that includes
    /// the current desktop (plus preserved gating/scheduling
    /// keys and other user configuration), for the heal
    /// rewrite to preserve.
    desktop_restriction: Option<AutostartDesktopRestriction>,
}

/// Registration a Windows Run value describes. A raw value
/// already naming `current_exe` in our own written form reports
/// `current_exe` directly, so an exotic path the parser would
/// mangle never triggers a rewrite-every-launch. An empty value
/// is simply unregistered (the probe already says off); a present
/// value naming nothing (`""`, whitespace, an unterminated quote)
/// is broken.
#[cfg(any(windows, test))]
fn windows_autostart_registration(value: &str, current_exe: &Path) -> AutostartRegistration {
    if value == windows_run_value(&current_exe.to_string_lossy()) {
        return AutostartRegistration {
            target: Some(current_exe.to_path_buf()),
            exec_broken: false,
            exec_needs_quoting: false,
            try_exec: None,
            desktop_restriction: None,
        };
    }
    let target = windows_run_target(value);
    AutostartRegistration {
        exec_broken: target.is_none() && !value.is_empty(),
        exec_needs_quoting: false,
        target,
        try_exec: None,
        desktop_restriction: None,
    }
}

/// Registration a LaunchAgent plist describes: broken when it
/// names no program at all. A `Disabled` plist also names a
/// program or not, but the heal gate is the probe, which already
/// reports a disabled entry off.
#[cfg(any(target_os = "macos", test))]
fn macos_autostart_registration(text: &str) -> AutostartRegistration {
    let target = launch_agent_program_target(text);
    AutostartRegistration {
        exec_broken: target.is_none(),
        exec_needs_quoting: false,
        target,
        try_exec: None,
        desktop_restriction: None,
    }
}

/// Whether an XDG entry's `OnlyShowIn`/`NotShowIn` desktop lists
/// keep it from autostarting on the current desktop
/// (`XDG_CURRENT_DESKTOP`, colon-separated, exact names like
/// `GNOME`/`KDE`). Such an entry is a deliberate per-desktop
/// configuration: it may autostart on another desktop, and the
/// heal must not turn it into an every-desktop entry (a
/// restriction including this desktop is preserved by the heal
/// rewrite instead). An empty `OnlyShowIn` list shows nowhere;
/// a restriction while the current desktop is unknown is treated
/// as excluding — the heal cannot prove the entry was meant to
/// run here, and not healing is the recoverable side.
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_desktop_excluded(text: &str, current_desktops: &[&str]) -> bool {
    let list = |key: &str| {
        autostart_entry_value(text, key).map(|value| {
            value
                .split(';')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
    };
    if let Some(only) = list("OnlyShowIn") {
        if only.is_empty()
            || current_desktops.is_empty()
            || !only
                .iter()
                .any(|name| current_desktops.contains(&name.as_str()))
        {
            return true;
        }
    }
    if let Some(not) = list("NotShowIn") {
        if !not.is_empty()
            && (current_desktops.is_empty()
                || not
                    .iter()
                    .any(|name| current_desktops.contains(&name.as_str())))
        {
            return true;
        }
    }
    false
}

/// Whether `key` is a plausible desktop-entry key: a base name
/// of ASCII alphanumerics and `-`, optionally with a localised
/// suffix (`Name[pt_BR]`, `Comment[sr@latin]` — locale
/// characters are alphanumerics plus `_`/`.`/`@`/`-`). Anything
/// else cannot be spliced into the healed entry as a key line
/// of its own, so it is not a user key worth carrying (the
/// desktop's own parser rejects such a line anyway).
#[cfg(any(target_os = "linux", test))]
fn desktop_key_plausible(key: &str) -> bool {
    let (base, locale) = match key.split_once('[') {
        Some((base, rest)) => match rest.strip_suffix(']') {
            Some(locale) => (base, Some(locale)),
            None => return false,
        },
        None => (key, None),
    };
    !base.is_empty()
        && base.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && locale.is_none_or(|locale| {
            !locale.is_empty()
                && locale
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
        })
}

/// Whether a raw desktop-entry value can be carried verbatim
/// into the healed entry: no control characters (a raw one
/// would corrupt the line structure) and only valid keyfile
/// escapes (`\\`, `\n`, `\t`, `\r`, `\s`, `\;` for a literal
/// list separator). An invalid escape makes the desktop reject
/// the whole entry, so carrying such a value would keep the
/// healed entry rejected — and, its `Exec` now current, never
/// revisited; the key is dropped instead, which loses nothing
/// the desktop could ever have read.
#[cfg(any(target_os = "linux", test))]
fn desktop_value_carryable(value: &str) -> bool {
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('\\' | 'n' | 't' | 'r' | 's' | ';') => {}
                _ => return false,
            },
            c if c.is_control() && c != '\t' => return false,
            _ => {}
        }
    }
    true
}

/// Insert `(key, value)` keeping last-key-wins semantics: an
/// earlier occurrence of the same key is removed, so the
/// healed entry never carries a duplicate key and the value
/// kept is the one the desktop would have used.
#[cfg(any(target_os = "linux", test))]
fn push_last_key(keys: &mut Vec<(String, String)>, key: String, value: String) {
    keys.retain(|(k, _)| *k != key);
    keys.push((key, value));
}

/// The `OnlyShowIn`/`NotShowIn` restriction (and the
/// `AUTOSTART_PRESERVED_KEYS` gating/scheduling keys, plus
/// every other non-conflicting user key/group) to preserve
/// across a heal rewrite, read from the entry's raw values
/// (last key wins). Outer `None` means something present
/// cannot be carried over faithfully — implausibly long, or
/// characters outside a plain desktop-name list
/// (`GNOME;KDE;`, names may carry `-`/`_`/`.`/`+`/spaces) or a
/// plain gating value (a KDE condition's
/// `file:group:key:default`, a phase name, a delay in seconds,
/// `true`/`false`), or more user configuration than the caps
/// below — so the entry must not be healed at all rather than
/// rewritten without it. An absent or empty restriction value
/// restricts nothing; with nothing else to carry either, the
/// result is `Some(None)`. The raw spelling (spacing,
/// trailing `;`, escapes) is kept verbatim so the healed
/// entry scopes and reads exactly as the old one did.
///
/// User keys carried verbatim are everything else in
/// `[Desktop Entry]` — unknown `X-…` keys, localised strings,
/// `Categories`/`Keywords`/`StartupWMClass`/`Actions`/… and
/// user-customised `Name`/`Comment`/`Icon`/`Terminal` — plus
/// the entry's other groups (`[Desktop Action …]` above all).
/// Never carried, because the heal rewrite owns them or they
/// would defeat it: `Type`/`Exec` (rewritten), `Hidden` /
/// `X-GNOME-Autostart-enabled` (the healed entry is enabled;
/// a disabled entry is never healed in the first place, so
/// only the enabled spelling could be present),
/// `DBusActivatable` (activation would bypass the
/// healed `Exec` entirely), the restriction/gating keys
/// handled above, a `TryExec` guard that does not parse to a
/// program (the desktop ignores such a guard, so dropping
/// it widens nothing; a parseable guard is carried and
/// dropped at heal time only if it proves stale), canonical-identical
/// `Name`/`Comment`/`Terminal=false` and our own installed
/// `Icon` path (the rewrite re-emits them, refreshed), empty
/// `Name`/`Comment`/`GenericName`/`Icon` (the canonical /
/// fallback value applies instead of an invalid empty one),
/// and known-boolean keys whose value is none of `true` /
/// `false` / `1` / `0` (GLib's boolean spellings; a
/// `Terminal=1` is a real setting, not garbage). A
/// `X-systemd-skip` key is carried verbatim like any other
/// user key: `true` keeps the systemd autostart generator
/// from generating a unit for the entry (the user may launch
/// it another way, or not at all on a systemd session), and
/// dropping it on heal would silently re-enable that path.
/// Lines with an implausible key or an invalid escape are
/// dropped rather than carried: the desktop cannot read a
/// value from them, so they configure nothing. (A line that
/// is not `key=value` at all declines the heal before this
/// runs — see `autostart_entry_structure_recognisable`.)
/// `#` comment lines are the opposite: they configure nothing
/// either, but they are the user's own notes (and often
/// commented-out configuration they may re-enable), so they
/// are carried verbatim, in order, with the group they sat in
/// (preamble comments before the first header; a comment in a
/// group whose header cannot be carried moves to the
/// preamble rather than being lost). A commented-out
/// disabling/`Exec` key stays commented out. Blank lines and
/// the original key order are not preserved: they carry no
/// information, and distinct keys read the same in any order.
/// A comment that cannot be carried verbatim within the caps
/// below (too long, too many, control characters) declines
/// the heal like any other uncarryable configuration, rather
/// than being silently dropped.
#[cfg(any(target_os = "linux", test))]
fn autostart_desktop_restriction(text: &str) -> Option<Option<AutostartDesktopRestriction>> {
    let mut restriction = AutostartDesktopRestriction::default();
    for (key, slot) in [
        ("OnlyShowIn", &mut restriction.only_show_in),
        ("NotShowIn", &mut restriction.not_show_in),
    ] {
        let Some(raw) = autostart_entry_value(text, key) else {
            continue;
        };
        if raw.split(';').all(|name| name.trim().is_empty()) {
            continue; // empty list: restricts nothing
        }
        let plausible = raw.len() <= 512
            && raw.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, ';' | '-' | '_' | '.' | '+' | ' ')
            });
        if !plausible {
            return None;
        }
        *slot = Some(raw);
    }
    for key in AUTOSTART_PRESERVED_KEYS {
        let Some(raw) = autostart_entry_value(text, key) else {
            continue;
        };
        if raw.is_empty() {
            continue; // empty value: gates/delays nothing
        }
        let plausible = raw.len() <= 512
            && raw.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, ';' | ':' | ',' | '-' | '_' | '.' | '+' | '/' | '=' | ' ')
            });
        if !plausible {
            return None;
        }
        restriction.extra_keys.push((key, raw));
    }
    // Every other user key/group (see the doc comment for what
    // is and is not carried). Caps bound what a heal splices
    // into the rewritten entry at startup; exceeding one is
    // the same cannot-carry-faithfully `None` as an implausible
    // restriction, never a silent partial drop.
    const MAX_USER_KEYS: usize = 256;
    const MAX_COMMENT_LINES: usize = 256;
    const MAX_EXTRA_GROUPS: usize = 64;
    const MAX_KEY_LEN: usize = 128;
    const MAX_VALUE_LEN: usize = 4096;
    const MAX_CARRIED_BYTES: usize = 64 * 1024;
    /// Known boolean keys: a value that is neither `true` nor
    /// `false` is not a setting the desktop can read.
    const BOOLEAN_KEYS: &[&str] = &[
        "Terminal",
        "StartupNotify",
        "NoDisplay",
        "PrefersNonDefaultGPU",
        "SingleMainWindow",
        "X-KDE-SubstituteUID",
    ];
    let mut carried_bytes = 0usize;
    let mut comment_line_count = 0usize;
    // Current group: `None` before the first header / inside a
    // group whose header cannot be carried, `Some(None)` for
    // `[Desktop Entry]` (a repeated header merges, like the
    // keyfile parser), `Some(Some(index))` into `extra_groups`.
    let mut group: Option<Option<usize>> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            // Verbatim, leading whitespace included, so the
            // note (or commented-out key) reads exactly as the
            // user left it; the caps and the control-character
            // rule decline the heal instead of dropping it.
            if raw_line.len() > MAX_VALUE_LEN
                || raw_line.chars().any(|c| c.is_control() && c != '\t')
                || comment_line_count >= MAX_COMMENT_LINES
            {
                return None;
            }
            comment_line_count += 1;
            carried_bytes += raw_line.len() + 1;
            if carried_bytes > MAX_CARRIED_BYTES {
                return None;
            }
            match group {
                Some(None) => restriction.comment_lines.push(raw_line.to_string()),
                Some(Some(index)) => restriction.extra_groups[index].2.push(raw_line.to_string()),
                // Before the first header, or inside a group
                // whose header cannot be carried: the preamble
                // keeps the note without inventing a group.
                None => restriction
                    .preamble_comment_lines
                    .push(raw_line.to_string()),
            }
            continue;
        }
        if line.starts_with('[') {
            // The group name is everything between the brackets,
            // spaces included: `[ Desktop Entry ]` is a group
            // named ` Desktop Entry `, not `[Desktop Entry]`
            // (the desktop-entry spec makes the spaces part of
            // the name, and GLib, KConfig and the systemd
            // autostart generator all treat it as a different
            // group that autostarts nothing). Trimming here
            // merged such a group's keys into the healed entry
            // and normalised a spaced action group into a live
            // one; keeping the name verbatim carries the group
            // over exactly as inert as the desktop found it.
            let Some(name) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            else {
                group = None;
                continue;
            };
            if name == "Desktop Entry" {
                group = Some(None);
                continue;
            }
            if name.is_empty()
                || name.len() > MAX_KEY_LEN
                || name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '[' | ']'))
            {
                group = None;
                continue;
            }
            group = Some(Some(
                match restriction
                    .extra_groups
                    .iter()
                    .position(|(existing, _, _)| existing == name)
                {
                    Some(index) => index,
                    None => {
                        if restriction.extra_groups.len() >= MAX_EXTRA_GROUPS {
                            return None;
                        }
                        carried_bytes += name.len();
                        restriction
                            .extra_groups
                            .push((name.to_string(), Vec::new(), Vec::new()));
                        restriction.extra_groups.len() - 1
                    }
                },
            ));
            continue;
        }
        let Some(group) = group else { continue };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.len() > MAX_KEY_LEN || value.len() > MAX_VALUE_LEN {
            return None;
        }
        if !desktop_key_plausible(key) {
            continue;
        }
        if !desktop_value_carryable(value) {
            // Last key wins even when the last occurrence is
            // malformed (an invalid escape the desktop cannot
            // read): drop any earlier carried occurrence, or
            // the healed entry would resurrect a value the
            // user superseded.
            match group {
                None => restriction.user_keys.retain(|(k, _)| k != key),
                Some(index) => restriction.extra_groups[index].1.retain(|(k, _)| k != key),
            }
            continue;
        }
        if group.is_none() {
            // Last key wins even when the last occurrence is a
            // form that is not carried (canonical name, empty
            // localised string, unparseable guard, …): drop any
            // earlier carried occurrence first, or the healed
            // entry would resurrect a superseded value.
            restriction.user_keys.retain(|(k, _)| k != key);
            // `[Desktop Entry]`: skip what the rewrite owns or
            // what would disable/bypass the healed entry.
            let base = key.split('[').next().unwrap_or(key);
            match key {
                "Type"
                | "Exec"
                | "Hidden"
                | "X-GNOME-Autostart-enabled"
                | "DBusActivatable"
                | "OnlyShowIn"
                | "NotShowIn" => continue,
                _ if AUTOSTART_PRESERVED_KEYS.contains(&key) => continue,
                "TryExec" => {
                    // Only a guard naming a program is carried;
                    // an empty/unparseable one is ignored by
                    // the desktop, so dropping it widens
                    // nothing.
                    match desktop_string_unescape(value) {
                        Some(path) if !path.is_empty() => {}
                        _ => continue,
                    }
                }
                "Name" if value == AUTOSTART_ENTRY_NAME => continue,
                "Comment" if value == AUTOSTART_ENTRY_COMMENT => continue,
                "Terminal" if value.eq_ignore_ascii_case("false") => continue,
                "Icon" if value.ends_with(AUTOSTART_ICON_REL_PATH) => continue,
                _ => {}
            }
            if value.is_empty() && matches!(base, "Name" | "Comment" | "GenericName" | "Icon") {
                continue;
            }
            if BOOLEAN_KEYS.contains(&base)
                && !value.eq_ignore_ascii_case("true")
                && !value.eq_ignore_ascii_case("false")
                && value != "1"
                && value != "0"
            {
                continue;
            }
            if restriction.user_keys.len() >= MAX_USER_KEYS
                && !restriction.user_keys.iter().any(|(k, _)| k == key)
            {
                return None;
            }
            carried_bytes += key.len() + value.len();
            if carried_bytes > MAX_CARRIED_BYTES {
                return None;
            }
            push_last_key(
                &mut restriction.user_keys,
                key.to_string(),
                value.to_string(),
            );
        } else if let Some(index) = group {
            let keys = &mut restriction.extra_groups[index].1;
            if keys.len() >= MAX_USER_KEYS && !keys.iter().any(|(k, _)| k == key) {
                return None;
            }
            carried_bytes += key.len() + value.len();
            if carried_bytes > MAX_CARRIED_BYTES {
                return None;
            }
            push_last_key(keys, key.to_string(), value.to_string());
        }
    }
    // The launcher's one meaningful argument, as the healed
    // entry's first argument (see `exec_nominimize`).
    restriction.exec_nominimize = autostart_entry_value(text, "Exec")
        .and_then(|value| autostart_exec_tokens(&value))
        .and_then(|tokens| tokens.into_iter().nth(1))
        .is_some_and(|token| token.iter().map(|(c, _)| *c).collect::<String>() == "nominimize");
    if restriction.only_show_in.is_none()
        && restriction.not_show_in.is_none()
        && restriction.extra_keys.is_empty()
        && restriction.user_keys.is_empty()
        && restriction.preamble_comment_lines.is_empty()
        && restriction.comment_lines.is_empty()
        && restriction.extra_groups.is_empty()
        && !restriction.exec_nominimize
    {
        Some(None)
    } else {
        Some(Some(restriction))
    }
}

/// Whether every line of an XDG autostart entry is a shape the
/// readers here can place: blank, a `#` comment, a well-formed
/// `[group]` header, or a `key=value` line. A `key=value` line
/// before the first header is placeable too: GLib's keyfile
/// parser rejects such a file whole, but the systemd autostart
/// generator ignores pre-header keys entirely and runs the
/// entry by its in-group keys (verified: a pre-header
/// `OnlyShowIn`/`Hidden`/`Exec`/`TryExec`/`Type` changes
/// nothing there), and every reader here likewise only reads
/// in-group keys — so healing a stale entry drops keys that
/// configured nothing and preserves the in-group restriction
/// that actually scoped it, instead of leaving it dead on
/// GLib desktops forever. Anything else — a line with no `=`
/// (a `;` comment included), an empty key, a header with
/// trailing junk, brackets or control characters in its name
/// (a tab included; the spec allows every ASCII character
/// except brackets and controls, and both GLib and the systemd
/// autostart generator reject such a file whole) — is never
/// healed, exactly like one with no recognisable
/// `[Desktop Entry]` header. Key names are not restricted
/// beyond non-empty: the parser accepts dotted/spaced custom
/// keys, and those configure nothing the heal must decline
/// over (they are simply not carried, see
/// `autostart_desktop_restriction`).
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_structure_recognisable(text: &str) -> bool {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            // No trimming inside the brackets: spaces are part
            // of the group name, so `[ ]` is a (valid, inert)
            // group named ` `, while a tab/control character in
            // the name rejects the whole file on the desktop.
            let Some(name) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            else {
                return false;
            };
            if name.is_empty()
                || name.contains(['[', ']'])
                || name.chars().any(|c| c.is_control())
            {
                return false;
            }
            continue;
        }
        // `key=value` before the first header is ignored by
        // systemd and by every reader here (see the doc
        // comment); any other pre-header shape declines.
        match line.split_once('=') {
            Some((key, _))
                if !key.trim().is_empty() && !key.chars().any(|c| c.is_control()) => {}
            _ => return false,
        }
    }
    true
}

/// Whether a key that decides what (or whether) the entry
/// launches appears in `[Desktop Entry]` with two different
/// values. Duplicate keys/groups are outside the desktop-entry
/// spec, and the parsers that launch autostart entries
/// disagree on them: GLib's keyfile parser keeps the LAST
/// value, while the systemd autostart generator keeps the
/// FIRST `Exec`/`Type`/`TryExec`/`OnlyShowIn`/`NotShowIn` and
/// ignores later ones (both verified against the system
/// parsers; `Hidden` is last-wins in both, so it is not
/// listed). Reading only the last value could therefore heal
/// an entry another launcher runs fine — `Exec` naming a live
/// copy first and a stale path second — or widen one it
/// scopes to another desktop. Identical duplicates agree in
/// every parser and stay healable; differing ones are left
/// exactly as found.
#[cfg(any(target_os = "linux", test))]
fn autostart_entry_conflicting_duplicate_key(text: &str) -> bool {
    const CRITICAL_KEYS: &[&str] = &["Type", "Exec", "TryExec", "OnlyShowIn", "NotShowIn"];
    let mut seen: Vec<(&str, &str)> = Vec::new();
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if !CRITICAL_KEYS.contains(&key) {
            continue;
        }
        match seen.iter().find(|(seen_key, _)| *seen_key == key) {
            Some((_, first)) if *first != value => return true,
            Some(_) => {}
            None => seen.push((key, value)),
        }
    }
    false
}

/// Registration an XDG autostart entry describes. A user-disabled
/// entry (`Hidden=true` / `X-GNOME-Autostart-enabled=false`) is
/// never broken for heal purposes, whatever its `Exec` looks
/// like: turning autostart off outside the app is respected, and
/// if the user turns it back on there the next launcher start
/// heals a then-enabled broken entry. The same protection covers
/// a non-`Application` `Type` and an `OnlyShowIn`/`NotShowIn`
/// restriction excluding `current_desktops`. A raw `Exec` already naming
/// `current_exe` in our own written form reports `current_exe`
/// directly, so an exotic path the parser would mangle never
/// triggers a rewrite-every-launch.
#[cfg(any(target_os = "linux", test))]
fn linux_autostart_registration_at(
    text: &str,
    current_exe: &Path,
    current_desktops: &[&str],
    entry_path: Option<&Path>,
    name_locales: Option<&AutostartLocaleCandidates>,
) -> AutostartRegistration {
    // Read past one leading BOM, as the systemd generator does
    // (see `autostart_entry_text`); the healed rewrite it may
    // trigger is plain text every desktop agrees on.
    let text = autostart_entry_text(text);
    // No recognisable `[Desktop Entry]` group (a header with
    // spaces inside the brackets, a trailing comment, or
    // no group at all): the desktop does not autostart this
    // file — the spaces are part of the group name in the
    // spec, GLib reads `[ Desktop Entry ]` as a distinct
    // group, KConfig does not trim inside the brackets, and
    // the systemd autostart generator generates no unit for
    // it (all verified) — and its keys — an `OnlyShowIn`
    // restriction above
    // all — sit outside any group the readers below can see, so
    // classifying it broken would heal-rewrite it as a plain
    // every-desktop entry, dropping that restriction and
    // enabling an autostart that never ran. Like an unreadable
    // entry, leave it exactly as found.
    if !text.lines().any(|line| line.trim() == "[Desktop Entry]") {
        return AutostartRegistration::default();
    }
    // Structurally malformed (see
    // `autostart_entry_structure_recognisable`): the desktop
    // rejects the whole file, so it autostarts nothing and an
    // unplaceable restriction may scope it. Never heal it into
    // an every-desktop entry that suddenly runs. (Pre-header
    // `key=value` lines are not malformed for this purpose:
    // systemd ignores them and the in-group keys govern.)
    if !autostart_entry_structure_recognisable(text) {
        return AutostartRegistration::default();
    }
    // A launch-deciding key duplicated with different values
    // (see `autostart_entry_conflicting_duplicate_key`): the
    // desktop parsers disagree on which value runs, so no
    // reading here can tell a broken entry from a live one
    // another launcher honours. Never heal it.
    if autostart_entry_conflicting_duplicate_key(text) {
        return AutostartRegistration::default();
    }
    if !autostart_entry_enabled(text) {
        return AutostartRegistration::default();
    }
    // Not an application entry (`Type=Link`/`Directory`/…), or
    // restricted away from this desktop: a deliberate
    // configuration that autostarts nothing here by design.
    // Never classify it broken — the heal rewrite would destroy
    // it and enable autostart the user scoped elsewhere. A
    // missing `Type` still proceeds: the entry sits in our
    // autostart file naming a program, and parsers accept it.
    if let Some(entry_type) = autostart_entry_value(text, "Type") {
        if entry_type != "Application" {
            return AutostartRegistration::default();
        }
    }
    if autostart_entry_desktop_excluded(text, current_desktops) {
        return AutostartRegistration::default();
    }
    // Included here, but scoped: the heal rewrite must preserve
    // the restriction. One that cannot be carried over
    // faithfully is a deliberate configuration we cannot
    // reproduce, so it is never healed either.
    let Some(desktop_restriction) = autostart_desktop_restriction(text) else {
        return AutostartRegistration::default();
    };
    // `TryExec` guard: a plain path string. An empty or
    // invalid-escape guard is ignored by the desktop (verified
    // against GLib: the entry still shows and launches), so it
    // is no guard at all here — classifying it broken would
    // heal-steal a healthy entry naming another live copy.
    // The unread guard is likewise not carried across a heal
    // triggered by the `Exec` (see
    // `autostart_desktop_restriction`), which widens nothing:
    // the desktop never read it.
    let try_exec = match autostart_entry_value(text, "TryExec") {
        None => None,
        Some(raw) => match desktop_string_unescape(&raw) {
            Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
            _ => None,
        },
    };
    match autostart_entry_exec_value(text) {
        Some(value) if value == autostart_exec_value(current_exe) => AutostartRegistration {
            target: Some(current_exe.to_path_buf()),
            exec_broken: false,
            exec_needs_quoting: false,
            try_exec,
            desktop_restriction,
        },
        Some(value) => {
            // Field codes alone name no program to launch at
            // login (see `autostart_exec_field_code_only`).
            if autostart_exec_field_code_only(&value) {
                return AutostartRegistration {
                    target: None,
                    exec_broken: true,
                    exec_needs_quoting: false,
                    try_exec,
                    desktop_restriction,
                };
            }
            // `%c`/`%k` embedded in the program token expand
            // from the entry's name and the entry file's own
            // location; a token this reader cannot expand
            // faithfully (unknown name/location, embedded
            // `%i`) is undecidable — never broken, never
            // probed by its literal text, so a working entry
            // is not healed away. A stale `TryExec` guard can
            // still heal it: the desktop skips the entry
            // whatever `Exec` expands to.
            let name = autostart_entry_name(text, name_locales);
            let expansion = AutostartExecExpansion {
                name: name.as_deref(),
                location: entry_path,
            };
            match autostart_exec_target(&value, &expansion) {
                AutostartExecTarget::Program(target) => {
                    // Already naming the running exe, but with a
                    // character that needs quoting left unquoted
                    // in the program token (an entry written
                    // before the writer quoted `=`/`[]`/`{}`/
                    // control characters, or by hand): heal it
                    // into the quoted form. Any other target is
                    // left exactly as found — a live other copy
                    // is never stolen to fix its quoting, and a
                    // gone one heals as stale anyway.
                    let exec_needs_quoting =
                        target == current_exe && autostart_exec_program_needs_quoting(&value);
                    AutostartRegistration {
                        target: Some(target),
                        exec_broken: false,
                        exec_needs_quoting,
                        try_exec,
                        desktop_restriction,
                    }
                }
                AutostartExecTarget::NoProgram => AutostartRegistration {
                    target: None,
                    exec_broken: true,
                    exec_needs_quoting: false,
                    try_exec,
                    desktop_restriction,
                },
                AutostartExecTarget::Unknown => AutostartRegistration {
                    target: None,
                    exec_broken: false,
                    exec_needs_quoting: false,
                    try_exec,
                    desktop_restriction,
                },
            }
        }
        // No `Exec` in [Desktop Entry] at all (one parked in a
        // [Desktop Action] section does not autostart anything).
        None => AutostartRegistration {
            target: None,
            exec_broken: true,
            exec_needs_quoting: false,
            try_exec,
            desktop_restriction,
        },
    }
}

/// [`linux_autostart_registration_at`] without a known entry
/// location (`%k` embedded in the program token then declines)
/// and without a session locale (only the unlocalised `Name`
/// can expand `%c`, beside the `Name[C]` chain disagreement).
#[cfg(test)]
fn linux_autostart_registration(
    text: &str,
    current_exe: &Path,
    current_desktops: &[&str],
) -> AutostartRegistration {
    let name_locales = autostart_locale_candidates(None, None, None, None);
    linux_autostart_registration_at(
        text,
        current_exe,
        current_desktops,
        None,
        name_locales.as_ref(),
    )
}

/// Registration of the entry inside `dir` (split out for tests).
/// Missing/unreadable/non-UTF-8 reads as the default registration:
/// never broken, so the heal leaves it exactly as found.
#[cfg(target_os = "linux")]
fn linux_autostart_registration_in(dir: &Path, current_exe: &Path) -> AutostartRegistration {
    let entry_path = dir.join(AUTOSTART_DESKTOP_FILE);
    match read_autostart_entry(&entry_path) {
        Ok(text) => {
            let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
            let desktops: Vec<&str> = desktops
                .split(':')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .collect();
            let name_locales = autostart_locale_candidates(
                std::env::var("LANGUAGE").ok().as_deref(),
                std::env::var("LC_ALL").ok().as_deref(),
                std::env::var("LC_MESSAGES").ok().as_deref(),
                std::env::var("LANG").ok().as_deref(),
            );
            linux_autostart_registration_at(
                &text,
                current_exe,
                &desktops,
                Some(&entry_path),
                name_locales.as_ref(),
            )
        }
        Err(_) => AutostartRegistration::default(),
    }
}

/// Registration the current OS autostart entry describes, when
/// one can be read.
#[cfg(windows)]
fn registered_autostart(current_exe: &Path) -> AutostartRegistration {
    let Some(data) = reg_query_value(RUN_KEY, AUTOSTART_LABEL) else {
        return AutostartRegistration::default();
    };
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let value = String::from_utf16_lossy(&units);
    windows_autostart_registration(value.trim_end_matches('\0'), current_exe)
}

#[cfg(target_os = "macos")]
fn registered_autostart(_current_exe: &Path) -> AutostartRegistration {
    match launch_agent_plist_path().and_then(|path| read_autostart_entry(&path).ok()) {
        Some(text) => macos_autostart_registration(&text),
        None => AutostartRegistration::default(),
    }
}

#[cfg(target_os = "linux")]
fn registered_autostart(current_exe: &Path) -> AutostartRegistration {
    match autostart_dir() {
        Some(dir) => linux_autostart_registration_in(&dir, current_exe),
        None => AutostartRegistration::default(),
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn registered_autostart(_current_exe: &Path) -> AutostartRegistration {
    AutostartRegistration::default()
}

/// Whether the registered target can actually be launched: an
/// executable regular file (symlinks followed). A target that
/// still exists but lost its execute bit, or is a directory,
/// launches nothing at login just like a missing one. Mode bits
/// only — an ACL-only executable would read as broken and heal
/// to the running exe, the recoverable side.
#[cfg(unix)]
fn autostart_target_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn autostart_target_executable(path: &Path) -> bool {
    path.exists()
}

/// Whether the desktop counts a `TryExec` guard candidate as
/// found: execute access for this user on a non-directory
/// (GLib's program lookup, verified against the system GLib —
/// an executable FIFO counts, a directory does not, and a
/// file only another user may execute does not). Deliberately
/// not [`autostart_target_executable`]: that one asks whether
/// an `Exec` target can be launched (a regular file), this
/// one mirrors the guard check that decides whether the
/// desktop skips the entry at all. Probing a guard the
/// desktop finds as stale would heal away a live entry, and
/// probing one it cannot execute as found would leave a
/// skipped entry unhealed while it probes registered.
#[cfg(any(target_os = "linux", test))]
fn autostart_try_exec_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn access(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> std::ffi::c_int;
        }
        // X_OK; a path with an interior NUL names nothing the
        // desktop could find either.
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string for
        // the duration of the call; `access` only reads it.
        if unsafe { access(c_path.as_ptr(), 1) } != 0 {
            return false;
        }
        !fs::metadata(path).map(|m| m.is_dir()).unwrap_or(true)
    }
    #[cfg(not(unix))]
    {
        autostart_target_executable(path)
    }
}

/// Upper bound on unique `PATH` directories probed for one
/// `TryExec` guard (see [`autostart_try_exec_candidates`]).
#[cfg(any(target_os = "linux", test))]
const AUTOSTART_TRY_EXEC_MAX_PATH_DIRS: usize = 256;

/// Upper bound on total `PATH` entries scanned (duplicates
/// included) while collecting `TryExec` candidates, so a
/// duplicate flood cannot stall the scan itself.
#[cfg(any(target_os = "linux", test))]
const AUTOSTART_TRY_EXEC_MAX_PATH_ENTRIES: usize = 4096;

/// Places the desktop resolves a `TryExec` guard program, as
/// candidate paths to probe for an executable file. The
/// desktop-entry spec: a non-absolute guard is looked up in
/// `PATH`. In practice (GLib's desktop-entry handling, verified
/// against the system GLib): a guard without a slash is searched
/// in each `PATH` directory (an empty `PATH` element means the
/// session working directory, a relative element is taken
/// relative to it); a guard with a slash is taken relative
/// to the session working directory and also joined onto
/// each `PATH` directory (the systemd generator only does the
/// former — verified — so a slash guard resolving solely via
/// a `PATH` join runs on GLib desktops and is skipped by
/// systemd; the union here is deliberate, as healing it would
/// steal an entry one launcher runs fine, exactly like a
/// conflicting duplicate key). The session working directory is
/// normally the home directory, and the session `PATH` normally
/// carries the standard directories plus `~/.local/bin`/`~/bin`
/// even when this process was launched with a stripped `PATH` —
/// all of those are candidates too, so a guard that resolves in
/// the session is never healed away just because this process
/// was launched from elsewhere with a thinner environment. Only
/// a guard found executable in none of them is stale. `None`
/// when `PATH` is implausibly long to probe within the startup
/// budget: undecidable, and unknown never heals. The `PATH`
/// scan is bounded lazily — at most
/// [`AUTOSTART_TRY_EXEC_MAX_PATH_DIRS`] unique directories and
/// [`AUTOSTART_TRY_EXEC_MAX_PATH_ENTRIES`] entries scanned,
/// mirroring the engine's OPEN FILE `PATH` searches — so a
/// huge or duplicate-flooded `PATH` is never fully collected
/// at startup before being declared unprobeable; duplicates
/// are dropped without consuming the unique budget, and order
/// plus empty/relative entries are preserved. Past either cap
/// the answer stays `None` rather than a truncated candidate
/// list, which could read as a stale guard and heal an entry
/// the desktop would have run.
#[cfg(any(target_os = "linux", test))]
fn autostart_try_exec_candidates(
    guard: &Path,
    path_var: Option<&std::ffi::OsStr>,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    if guard.is_absolute() {
        return Some(vec![guard.to_path_buf()]);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut push = |candidate: PathBuf| {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    let has_slash = guard.components().count() > 1;
    if has_slash {
        // Relative to the session working directory (normally
        // home), and to this process's, in case they differ.
        if let Some(home) = home {
            push(home.join(guard));
        }
        if let Some(cwd) = cwd {
            push(cwd.join(guard));
        }
    }
    // Standard session locations, probed before `PATH` so a
    // guard resolving there is found even if a `PATH` entry sits
    // on a dead share and eats the probe budget.
    for dir in [
        "/usr/local/bin",
        "/usr/local/sbin",
        "/usr/bin",
        "/usr/sbin",
        "/bin",
        "/sbin",
        "/snap/bin",
    ] {
        push(Path::new(dir).join(guard));
    }
    if let Some(home) = home {
        push(home.join(".local/bin").join(guard));
        push(home.join("bin").join(guard));
    }
    if let Some(path_var) = path_var {
        // Scan lazily and stop at the caps: collecting the
        // whole value first would materialise an unbounded
        // `PATH` before the length check could reject it.
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut scanned = 0usize;
        for dir in std::env::split_paths(path_var) {
            scanned += 1;
            if scanned > AUTOSTART_TRY_EXEC_MAX_PATH_ENTRIES {
                return None;
            }
            if seen.contains(&dir) {
                continue;
            }
            if seen.len() >= AUTOSTART_TRY_EXEC_MAX_PATH_DIRS {
                return None;
            }
            seen.push(dir.clone());
            if dir.as_os_str().is_empty() {
                // Empty element: the session working directory.
                if let Some(home) = home {
                    push(home.join(guard));
                }
                if let Some(cwd) = cwd {
                    push(cwd.join(guard));
                }
            } else if dir.is_absolute() {
                push(dir.join(guard));
            } else {
                // Relative element: relative to the session
                // working directory (normally home).
                if let Some(home) = home {
                    push(home.join(&dir).join(guard));
                }
                if let Some(cwd) = cwd {
                    push(cwd.join(&dir).join(guard));
                }
            }
        }
    }
    Some(candidates)
}

/// Combine bounded candidate probes into the guard answer: found
/// executable anywhere is found, whatever else timed out; not
/// found anywhere but some candidate unknown is unknown (the
/// guard may live on the dead share); only every candidate
/// definitely missing/not executable is a stale guard.
#[cfg(any(target_os = "linux", test))]
fn autostart_try_exec_probe_combine(answers: &[Option<bool>]) -> Option<bool> {
    if answers.iter().any(|a| *a == Some(true)) {
        Some(true)
    } else if answers.is_empty() || answers.iter().any(|a| a.is_none()) {
        None
    } else {
        Some(false)
    }
}

/// Whether the desktop will find the `TryExec` guard executable
/// (see [`autostart_try_exec_candidates`]), probed bounded so a
/// candidate on a dead share cannot hang startup. `None` =
/// unknown, which never heals.
#[cfg(target_os = "linux")]
fn autostart_try_exec_found(guard: &Path) -> Option<bool> {
    let path_var = std::env::var_os("PATH");
    let cwd = std::env::current_dir().ok();
    let home = openrecorder_engine::absolute_base_dir(
        directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()),
    );
    let candidates =
        autostart_try_exec_candidates(guard, path_var.as_deref(), cwd.as_deref(), home.as_deref())?;
    let answers = probe_paths_bounded(&candidates, |p| autostart_try_exec_executable(p));
    autostart_try_exec_probe_combine(&answers)
}

#[cfg(not(target_os = "linux"))]
fn autostart_try_exec_found(_guard: &Path) -> Option<bool> {
    // `TryExec` only exists on the Linux entry; no guard is ever
    // registered here, so this is unreachable in practice.
    None
}

/// Pure `TryExec` heal decision: an enabled entry whose guard
/// program is definitely missing/not executable — absolute, or
/// relative and resolved nowhere the desktop looks — is skipped
/// by the desktop at login, so rewrite it (dropping the stale
/// guard, like Settings OK). Unknown (bounded-probe timeout, an
/// unprobeable `PATH`) never heals, matching the stale-target
/// rule. The probe is not called for a disabled entry or an
/// entry without a guard.
fn autostart_try_exec_heal_needed(
    enabled: bool,
    try_exec: Option<&Path>,
    probe_found: impl FnOnce(&Path) -> Option<bool>,
) -> bool {
    enabled && try_exec.is_some_and(|guard| probe_found(guard) == Some(false))
}

/// Restriction/user configuration the heal rewrite carries: the
/// entry's preserved scope (`OnlyShowIn`/`NotShowIn`, gating keys
/// and other user keys) verbatim, except a `TryExec` guard that
/// proved stale (`Some(Some(false))` — present, and definitely
/// resolved nowhere the desktop looks, relative guards included)
/// is dropped, or the healed entry would stay skipped. A live
/// or unknown guard is kept: dropping it would widen the entry
/// exactly like dropping the desktop restriction.
fn autostart_restriction_for_heal(
    restriction: Option<&AutostartDesktopRestriction>,
    try_exec_found: Option<Option<bool>>,
) -> Option<AutostartDesktopRestriction> {
    let mut restriction = restriction.cloned();
    if try_exec_found == Some(Some(false)) {
        if let Some(restriction) = &mut restriction {
            restriction.user_keys.retain(|(key, _)| key != "TryExec");
        }
    }
    restriction
}

/// Heal a stale or broken autostart entry at launcher startup
/// (see the section comment for the exact, narrow conditions).
/// Launcher only: the entry launches the launcher exe, so the
/// recorder must never call this — it would repoint the entry at
/// itself. Best effort: a failed rewrite is logged and startup
/// continues; the next launch (or Settings OK) retries.
pub fn heal_stale_auto_start_registration() {
    if auto_start_probe() != Some(true) {
        return;
    }
    let Ok(current_exe) = std::env::current_exe() else {
        return;
    };
    let registration = registered_autostart(&current_exe);
    // The registered target is store-controlled text and this runs
    // synchronously at startup, before the window: probe it
    // bounded, so a target on a dead share cannot hang the launch
    // (and an unknown answer leaves the entry untouched).
    let mut heal = autostart_heal_needed_probed(
        true,
        registration.target.as_deref(),
        registration.exec_broken,
        registration.exec_needs_quoting,
        &current_exe,
        |t| probe_paths_bounded(&[t.to_path_buf()], |p| autostart_target_executable(p))[0],
    );
    // A carried `TryExec` guard is preserved across the heal
    // rewrite unless it proves stale: dropping a live guard
    // would widen the entry exactly like dropping a desktop
    // restriction, while keeping a stale one would leave the
    // healed entry skipped (and, its `Exec` now current, the
    // guard check below is what would heal it next launch).
    // Unknown keeps the guard, the recoverable side. Probed
    // once, bounded, and only when a guard is registered.
    let try_exec_found = registration
        .try_exec
        .as_deref()
        .map(autostart_try_exec_found);
    if !heal {
        // Healthy `Exec`, stale `TryExec` guard: the desktop
        // skips the entry, so it still launches nothing.
        heal = autostart_try_exec_heal_needed(true, registration.try_exec.as_deref(), |_| {
            try_exec_found.flatten()
        });
    }
    if heal {
        let restriction = autostart_restriction_for_heal(
            registration.desktop_restriction.as_ref(),
            try_exec_found,
        );
        if let Err(e) = apply_auto_start_heal(restriction.as_ref()) {
            // The error can embed the executable path verbatim; one
            // bounded escaped line, so a newline/control/bidi char
            // in it cannot forge extra log lines and an
            // extreme-length path cannot bloat the log. An ordinary
            // error renders exactly as before.
            openrecorder_engine::err_line!(
                "openrecorder-launcher: cannot heal autostart entry: {}",
                crate::file_drop::path_notice_line(Path::new(&e.to_string()))
            );
        }
    }
}

// ---------------- launcher-only settings store -------------------------------

// The canonical store name (`settings_store::LAUNCHER_SETTINGS_FILE`)
// is owned by the engine's settings store so its shared writer
// recognises the file (and applies the shared lossy predicate)
// even on a direct write that never ran this module's preserve
// step.

/// Launcher-only persisted settings — currently just `AutoStart`. Kept
/// out of [`LauncherStore`] (owned by `launcher.rs`, shared with the
/// window bead) and out of the engine [`Settings`] (which is the
/// recorder's store). JSON field names use PascalCase like the other
/// stores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
#[derive(Default)]
pub struct LauncherSettingsStore {
    /// `Settings.AutoStart` — true when the `...\CurrentVersion\Run`
    /// value "OpenMacroRecorder Hotkey Launcher" exists. Default false.
    pub auto_start: bool,
}

/// `<config>/OpenMacroRecorder/launcher_settings.json`.
pub fn launcher_settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(settings_store::LAUNCHER_SETTINGS_FILE))
}

/// Load from the platform path; missing/unreadable/corrupt -> default
/// (same fallbacks as [`LauncherStore::load`]).
pub fn load_launcher_settings() -> LauncherSettingsStore {
    match launcher_settings_path() {
        Some(path) => load_launcher_settings_from(&path),
        None => LauncherSettingsStore::default(),
    }
}

pub fn load_launcher_settings_from(path: &Path) -> LauncherSettingsStore {
    let store = read_launcher_settings_from(path);
    // Record the merge base for the next save: an `AutoStart`
    // edit another writer makes after this load must not lose to
    // a save that did not change it in this session (the launcher
    // stores' analogue of the settings per-key merge).
    crate::launcher::record_launcher_settings_snapshot(path, store.auto_start);
    store
}

/// Read the platform store without recording a merge base — for
/// readers (the Settings commit's pre-commit snapshot) that must
/// not move the base the next save defers to.
fn read_launcher_settings() -> LauncherSettingsStore {
    match launcher_settings_path() {
        Some(path) => read_launcher_settings_from(&path),
        None => LauncherSettingsStore::default(),
    }
}

fn read_launcher_settings_from(path: &Path) -> LauncherSettingsStore {
    match settings_store::read_store_text(path) {
        Ok(text) => parse_launcher_settings(&text).unwrap_or_default(),
        Err(_) => LauncherSettingsStore::default(),
    }
}

/// Parse one `launcher_settings.json` document; `None` when it is
/// not a JSON object at all. Per-field tolerant parse
/// (w10-settings-lenient-siblings-ftx): an `AutoStart` that is
/// not one of the unambiguous boolean spellings the sibling
/// stores coerce (`1`, `1.0`, `"true"`, `"1"`, `"yes"`) falls back to
/// the `false` default instead of resetting the document. A
/// case-variant spelling (`autostart`) loads as the
/// key, like settings.json — the exact spelling is authoritative
/// over a variant shadow and the last variant wins among
/// variants. Unknown keys are not carried in memory: the save
/// merges them verbatim from the document currently on disk.
fn parse_launcher_settings(text: &str) -> Option<LauncherSettingsStore> {
    let serde_json::Value::Object(map) = settings_store::parse_store_value(text)? else {
        return None;
    };
    let mut exact: Option<&serde_json::Value> = None;
    let mut variant: Option<&serde_json::Value> = None;
    // A recognized padded `" AutoStart "` loads as the key;
    // ambiguous padded spellings stay foreign for the save
    // merge (exact/case-variant claims win as before).
    let padded =
        settings_store::unambiguous_padded_keys(map.keys().map(String::as_str), &["AutoStart"]);
    for (key, value) in &map {
        if key == "AutoStart" {
            exact = Some(value);
        } else if key.eq_ignore_ascii_case("AutoStart") || padded.contains_key(key) {
            variant = Some(value);
        }
    }
    Some(LauncherSettingsStore {
        auto_start: exact
            .or(variant)
            .and_then(crate::launcher::coerce_bool)
            .unwrap_or_default(),
    })
}

/// Write to the platform path, creating the config dir. Returns
/// the merged `AutoStart` value that was written, so the caller
/// mirrors that — not its in-memory copy — into the OS
/// login-item registration.
pub fn save_launcher_settings(store: &LauncherSettingsStore) -> io::Result<bool> {
    match launcher_settings_path() {
        Some(path) => save_launcher_settings_to(&path, store),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no platform config directory",
        )),
    }
}

pub fn save_launcher_settings_to(path: &Path, store: &LauncherSettingsStore) -> io::Result<bool> {
    save_launcher_settings_to_with_lock_timeout(
        path,
        store,
        crate::launcher::LAUNCHER_STORE_LOCK_TIMEOUT,
    )
}

/// [`save_launcher_settings_to`] with an explicit store-lock
/// wait, so tests can exercise contention and the fail-open
/// bound without waiting out the production timeout.
fn save_launcher_settings_to_with_lock_timeout(
    path: &Path,
    store: &LauncherSettingsStore,
    lock_timeout: std::time::Duration,
) -> io::Result<bool> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            crate::config_dir::ensure_app_config_dir(dir)?;
        }
    }
    // Same cross-process discipline as `launcher.json`: the
    // merge below is a read-modify-write, so hold the store
    // lock across preserve + merge + write + snapshot or two
    // copies saving together can rename over each other's
    // commit. Fail-open past the bound, with a warning, rather
    // than hanging the dialog or dropping the write (see
    // `crate::launcher::acquire_launcher_store_lock`).
    let _lock = crate::launcher::acquire_launcher_store_lock(path, lock_timeout);
    if _lock.is_none() {
        openrecorder_engine::err_line!(
            "warning: launcher store lock unavailable for {}; saving unlocked",
            path.display()
        );
    }
    // The lossy predicate lives in the engine settings store,
    // shared with the writer's own on-disk check: this preserve
    // step and a direct writer call now judge the file by the
    // same rule, so skipping this step (another process, a
    // direct call) no longer loses a wrong-typed `AutoStart`
    // or a case-variant spelling when every backup slot is
    // blocked.
    settings_store::preserve_store_before_save(
        path,
        settings_store::StoreShape::Object,
        settings_store::launcher_settings_document_is_lossy,
    );
    // Three-way merge like the settings per-key merge: when this
    // session did not change `AutoStart` since its load, the
    // document currently on disk wins, so a foreign edit after
    // load survives. A deleted file is a reset to the default; a
    // corrupt one falls back to our value (the preserve step has
    // `.bak`-guarded its bytes). With no load snapshot the save
    // writes whole, as before.
    let effective = match crate::launcher::launcher_settings_snapshot(path) {
        Some(base) if base == store.auto_start => match settings_store::read_store_text(path) {
            Ok(text) => {
                parse_launcher_settings(&text).map_or(store.auto_start, |disk| disk.auto_start)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(_) => store.auto_start,
        },
        _ => store.auto_start,
    };
    let json = serde_json::to_string_pretty(&LauncherSettingsStore {
        auto_start: effective,
    })
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // Foreign/future keys stay verbatim; a case-variant spelling
    // is healed away, not merged.
    let json = crate::launcher::merge_foreign_top_keys(path, &["AutoStart"], json);
    settings_store::write_json_atomic(path, &json)?;
    // Merge base is OUR value, not the merged one: an unchanged
    // key carrying a foreign value must keep deferring to disk
    // on the next save (same rule as the settings merge).
    crate::launcher::record_launcher_settings_snapshot(path, store.auto_start);
    Ok(effective)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN};
    use crate::launcher::MAX_HOTKEYS;
    use openrecorder_engine::backends::MockHost;
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("launcher-dlg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry() -> HotkeyEntry {
        HotkeyEntry {
            vk: 0x58,
            modifier: MOD_CTRL | MOD_ALT,
            path: PathBuf::new(),
            enabled: true,
            registered: false,
            extra: Default::default(),
        }
    }

    #[test]
    fn windows_run_value_quotes_exe_path() {
        // Unquoted, a Program Files install makes the shell run
        // `C:\Program` at logon — autostart silently never happens.
        assert_eq!(
            windows_run_value(r"C:\Program Files\OpenMacroRecorder\launcher.exe"),
            r#""C:\Program Files\OpenMacroRecorder\launcher.exe""#
        );
    }

    #[test]
    fn run_value_probe_counts_long_and_unterminated_values() {
        // Missing value / empty string -> not registered.
        assert!(!run_value_present(2, &[]));
        assert!(!run_value_present(0, &[0, 0]));
        assert!(!run_value_present(0, &[]));
        // Normal quoted path, and a value stored without trailing NUL.
        assert!(run_value_present(0, b"\"\0C\0"));
        assert!(run_value_present(0, b"x\0"));
        // ERROR_MORE_DATA: value exists but overflowed the 1 KiB
        // probe buffer (long install path) — previously probed
        // disabled, so an unrelated Settings OK deleted it.
        assert!(run_value_present(234, &[0u8; 1024]));
    }

    #[test]
    fn pasted_crlf_path_is_sanitized() {
        // Pasting a CRLF path into the single-line tbPath: Slint turns
        // `\n` into a space but keeps the `\r`, so the pasted path to
        // an existing "my macro.mcr" failed File.Exists and the raw CR
        // stuck on the entry via the failed-OK mutation.
        let dir = temp_dir("crlf");
        let mcr = dir.join("my macro.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let pasted = format!("{}\r macro.mcr", dir.join("my").to_string_lossy());
        let d = HotkeyDraft {
            path: pasted,
            vk: 1,
            modifier: 0,
            verbatim_path: None,
            verbatim_display: None,
        };
        let mut e = entry();
        assert_eq!(d.commit(&mut e), Ok(()));
        assert_eq!(e.path, mcr);
        // Failed-OK mutation must not persist a raw CR either.
        let d = HotkeyDraft {
            path: "no\r such.mcr".into(),
            vk: 1,
            modifier: 0,
            verbatim_path: None,
            verbatim_display: None,
        };
        d.apply_unchecked(&mut e);
        assert_eq!(e.path, Path::new("no such.mcr"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn draft_roundtrip_preserves_win_bit() {
        // The capture control assigns and displays Win (bit 8), so the
        // draft round-trip keeps it instead of masking it away.
        let mut e = entry();
        e.modifier = MOD_CTRL | MOD_WIN;
        let draft = HotkeyDraft::from_entry(&e);
        assert_eq!(draft.modifier, MOD_CTRL | MOD_WIN);
        assert_eq!(draft.vk, 0x58);

        // commit writes the masked modifier back.
        let mut target = HotkeyEntry {
            enabled: false, // untouched by the dialog
            ..Default::default()
        };
        let d = HotkeyDraft {
            path: String::new(),
            vk: 0x59,
            modifier: MOD_SHIFT | MOD_WIN,
            verbatim_path: None,
            verbatim_display: None,
        };
        // path invalid -> commit fails before writing anything
        assert!(d.commit(&mut target).is_err());
        assert_eq!(target.vk, 0);
        assert!(!target.enabled);
    }

    #[test]
    fn garbage_vk_draft_never_commits() {
        // EditHotkey on a garbage-VK entry used to display "None"
        // (vk <= 0) or "999999"/"?" (vk > 255) while OK wrote the
        // garbage straight back — the chord looked unbound but
        // stayed enabled-and-unregistrable forever. The draft now
        // sanitizes like the settings hotkeys: garbage seeds and
        // commits as unbound (0), OK is gated on the path alone
        // (never blocked by the VK), and valid VKs pass through.
        let dir = temp_dir("garbage-vk");
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let good = mcr.to_string_lossy().to_string();

        for garbage in [-1, -999, 256, 999_999, i32::MAX, i32::MIN] {
            let mut e = entry();
            e.vk = garbage;
            assert_eq!(HotkeyDraft::from_entry(&e).vk, 0, "seed {garbage}");
            let d = HotkeyDraft {
                path: good.clone(),
                vk: garbage,
                modifier: MOD_CTRL,
                verbatim_path: None,
                verbatim_display: None,
            };
            let mut target = entry();
            assert_eq!(d.commit(&mut target), Ok(()), "commit {garbage}");
            assert_eq!(target.vk, 0, "commit {garbage}");
            d.apply_unchecked(&mut target);
            assert_eq!(target.vk, 0, "apply_unchecked {garbage}");
        }
        let mut e = entry();
        e.vk = 226; // OEM code: valid, untouched
        assert_eq!(HotkeyDraft::from_entry(&e).vk, 226);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn win_key_vk_draft_never_commits() {
        // A stored LWin/RWin VK (91/92, hand-edited or imported —
        // capture clears a bare Win press and can never produce
        // it) renders as "None" in the capture control, modifiers
        // included, yet OK wrote it straight back and the runtime
        // armed the Win key itself: an invisible binding the user
        // could neither see nor clear from the dialog. Like the
        // out-of-range garbage above, it seeds and commits as
        // unbound so display, commit and registration agree; the
        // store load heals it the same way (with the original
        // preserved as `.bak` on save), so startup never arms it
        // either. Path/enabled/modifiers survive per-field.
        let dir = temp_dir("win-key-vk");
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let good = mcr.to_string_lossy().to_string();

        for win_vk in [91, 92] {
            let mut e = entry();
            e.vk = win_vk;
            e.modifier = MOD_CTRL;
            assert_eq!(HotkeyDraft::from_entry(&e).vk, 0, "seed {win_vk}");
            let d = HotkeyDraft {
                path: good.clone(),
                vk: win_vk,
                modifier: MOD_CTRL,
                verbatim_path: None,
                verbatim_display: None,
            };
            let mut target = entry();
            assert_eq!(d.commit(&mut target), Ok(()), "commit {win_vk}");
            assert_eq!(target.vk, 0, "commit {win_vk}");
            assert_eq!(target.modifier, MOD_CTRL, "commit {win_vk}");
            d.apply_unchecked(&mut target);
            assert_eq!(target.vk, 0, "apply_unchecked {win_vk}");
        }

        let store_path = dir.join("launcher.json");
        let original = format!(
            "{{\"Hotkeys\":[{{\"Key\":91,\"Modifier\":2,\"Path\":{:?},\"Enabled\":true}}],\
             \"StartLauncherMinimized\":false}}",
            good
        );
        fs::write(&store_path, &original).unwrap();
        let loaded = LauncherStore::load_from(&store_path);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].vk, 0, "load heals Win-key VK");
        assert!(loaded.entries[0].enabled);
        loaded.save_to(&store_path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original,
            "healing save preserves the original store"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nul_path_entry_heals_at_load_save_and_draft() {
        // A stored entry path with an embedded NUL (hand-edited or
        // imported store) names no file on any filesystem: the row
        // armed its chord yet replay's File.Exists gate refused it
        // forever, and an untouched Edit OK wrote the garbage
        // spelling straight back. Heal the path alone to empty at
        // load/save/draft — vk/modifier/enabled/unknown keys and
        // valid sibling entries survive per-field, like the
        // undecodable-path fallback — and count it lossy so the
        // healing save preserves the original store as `.bak`.
        let dir = temp_dir("nul-path");
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let good = mcr.to_string_lossy().to_string();

        // Draft boundaries, entry constructed in memory.
        let mut e = entry();
        e.path = PathBuf::from("/macros/a\0b.mcr");
        let seeded = HotkeyDraft::from_entry(&e);
        assert_eq!(seeded.path, "", "seed shows empty, not invisible NUL");
        assert_eq!(seeded.verbatim_path, None);
        assert_eq!(seeded.vk, e.vk, "binding survives the heal");
        let d = HotkeyDraft {
            path: "/macros/a\0b.mcr".into(),
            vk: 0x58,
            modifier: MOD_CTRL,
            verbatim_path: None,
            verbatim_display: None,
        };
        let mut target = entry();
        target.path = mcr.clone();
        assert_eq!(d.commit(&mut target), Err(INVALID_PATH_MESSAGE));
        assert_eq!(target.path, mcr, "rejected commit writes nothing");
        d.apply_unchecked(&mut target);
        assert_eq!(target.path, PathBuf::new(), "failed-OK heal");
        // A verbatim NUL spelling heals the same way.
        let d = HotkeyDraft {
            path: "/macros/a\0b.mcr".into(),
            vk: 0x58,
            modifier: MOD_CTRL,
            verbatim_path: Some(PathBuf::from("/macros/a\0b.mcr")),
            verbatim_display: None,
        };
        d.apply_unchecked(&mut target);
        assert_eq!(target.path, PathBuf::new(), "verbatim failed-OK heal");

        // Store load/save: NUL entry healed, valid sibling and
        // per-entry unknown keys untouched, original kept as .bak.
        let store_path = dir.join("launcher.json");
        let original = format!(
            "{{\"Hotkeys\":[\
             {{\"Key\":88,\"Modifier\":2,\"Path\":\"/macros/a\\u0000b.mcr\",\
              \"Enabled\":true,\"Future\":1}},\
             {{\"Key\":89,\"Modifier\":0,\"Path\":{good:?},\"Enabled\":false}}],\
             \"StartLauncherMinimized\":false}}"
        );
        fs::write(&store_path, &original).unwrap();
        let loaded = LauncherStore::load_from(&store_path);
        assert_eq!(loaded.entries.len(), 2, "no entry dropped");
        assert_eq!(loaded.entries[0].path, PathBuf::new(), "load heals");
        assert_eq!(loaded.entries[0].vk, 88);
        assert_eq!(loaded.entries[0].modifier, MOD_CTRL);
        assert!(loaded.entries[0].enabled);
        assert_eq!(loaded.entries[0].extra["Future"], 1);
        assert!(!loaded.entries[0].macro_file_exists(), "replay gate");
        assert_eq!(loaded.entries[1].path, mcr, "valid sibling intact");
        assert!(!loaded.entries[1].enabled);
        loaded.save_to(&store_path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original,
            "healing save preserves the original store"
        );
        let saved = fs::read_to_string(&store_path).unwrap();
        assert!(!saved.contains("\\u0000"), "saved store carries no NUL");
        let reloaded = LauncherStore::load_from(&store_path);
        assert_eq!(reloaded.entries[0].path, PathBuf::new());
        assert_eq!(reloaded.entries[1].path, mcr);

        // Save-side heal: an in-memory NUL entry (never loaded)
        // must not mint the garbage spelling into a clean store.
        let clean_path = dir.join("clean.json");
        let mut store = LauncherStore::default();
        let mut bad = entry();
        bad.path = PathBuf::from("\0");
        store.entries = vec![bad];
        store.save_to(&clean_path).unwrap();
        assert_eq!(
            LauncherStore::load_from(&clean_path).entries[0].path,
            PathBuf::new()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ok_validation_matches_cs() {
        let dir = temp_dir("valid");
        let mcr = dir.join("test.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let good = mcr.to_string_lossy().to_string();

        let mut e = entry();
        // blank / whitespace-only -> invalid (trim check)
        for bad in ["", "   ", "\t\n"] {
            let d = HotkeyDraft {
                path: bad.into(),
                vk: 1,
                modifier: 0,
                verbatim_path: None,
                verbatim_display: None,
            };
            assert_eq!(d.commit(&mut e), Err(INVALID_PATH_MESSAGE));
        }
        // nonexistent -> invalid
        let d = HotkeyDraft {
            path: dir.join("nope.mcr").to_string_lossy().into(),
            vk: 1,
            modifier: 0,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(d.commit(&mut e), Err(INVALID_PATH_MESSAGE));
        // directory is not a file (File.Exists == false for dirs)
        let d = HotkeyDraft {
            path: dir.to_string_lossy().into(),
            vk: 1,
            modifier: 0,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(d.commit(&mut e), Err(INVALID_PATH_MESSAGE));
        // trailing whitespace strips before the existence check
        // (a padded paste names the same file; rejecting it only
        // punished the paste) and the trimmed spelling stores.
        let d = HotkeyDraft {
            path: format!("{good} "),
            vk: 1,
            modifier: 0,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(d.commit(&mut e), Ok(()));
        assert_eq!(e.path, good);

        // valid path commits path/vk/modifier, keeps enabled
        let d = HotkeyDraft {
            path: good.clone(),
            vk: 0x59,
            modifier: MOD_SHIFT | MOD_WIN,
            verbatim_path: None,
            verbatim_display: None,
        };
        e.enabled = false;
        assert_eq!(d.commit(&mut e), Ok(()));
        assert_eq!(e.path, good);
        assert_eq!(e.vk, 0x59);
        assert_eq!(e.modifier, MOD_SHIFT | MOD_WIN); // Win kept
        assert!(!e.enabled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_relative_path_is_stored_absolute() {
        // A hand-typed relative path validates against THIS process's
        // cwd on OK, but the entry is persisted (launcher.json /
        // registry) and replayed by later processes whose cwd depends
        // on how they were launched (terminal vs autostart vs Run
        // key) — the stored relative spelling then silently fails
        // the `File.Exists` replay gate, or worse resolves to a
        // same-named file elsewhere. Same relative-storage bug class
        // `edit_flow` absolutizes for `_strCurrentFile`; commit must
        // pin the path to the cwd that just validated it. An
        // already-absolute spelling keeps its exact form (covered by
        // `ok_validation_matches_cs`).
        let name = format!("orw-launcher-rel-{}.mcr", std::process::id());
        fs::write(&name, "Keyboard : A : KeyDown\n").unwrap();
        let mut e = entry();
        let d = HotkeyDraft {
            path: format!("./{name}"),
            vk: 0x59,
            modifier: MOD_CTRL,
            verbatim_path: None,
            verbatim_display: None,
        };
        let result = d.commit(&mut e);
        let stored = e.path.clone();
        // Clean up before asserting so a failure leaves no litter in
        // the crate directory (the test cwd).
        let _ = fs::remove_file(&name);
        assert_eq!(result, Ok(()));
        assert!(
            stored.is_absolute(),
            "commit stored relative path {stored:?}"
        );
        assert_eq!(stored, std::path::absolute(&name).unwrap());
    }

    #[test]
    fn macro_path_valid_helper() {
        let dir = temp_dir("helper");
        let f = dir.join("a.mcr");
        fs::write(&f, "x").unwrap();
        let p = f.to_string_lossy().to_string();
        assert!(macro_path_valid(&p));
        assert!(!macro_path_valid("  "));
        assert!(!macro_path_valid(&format!("{p} ")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_accepts_quoted_and_padded_macro_path() {
        // Regression: a quoted "copy as path" paste (or stray
        // surrounding spaces) failed validation even though the
        // macro file existed, because the existence check saw the
        // quoted spelling literally.
        let dir = temp_dir("quoted");
        let mcr = dir.join("ok.mcr");
        fs::write(&mcr, "x").unwrap();
        let p = mcr.to_string_lossy().to_string();
        for spelling in [format!("\"{p}\""), format!("  {p}  ")] {
            let mut e = entry();
            let d = HotkeyDraft {
                path: spelling,
                vk: 0x59,
                modifier: MOD_CTRL,
                verbatim_path: None,
                verbatim_display: None,
            };
            assert_eq!(d.commit(&mut e), Ok(()));
            assert_eq!(e.path, p);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Renaming an entry by typing (or loading from the store) a
    /// trailing-separator spelling of an existing macro file —
    /// `a.mcr/`, `a.mcr//`, `a.mcr/.` — must commit the file it
    /// names, like the read-side path resolution elsewhere: the
    /// spelled form stats as ENOTDIR, so OK used to reject a file
    /// that was right there, and a stored entry spelled that way
    /// could neither replay nor be OK'd untouched. The healed
    /// spelling is what stores (the replay gate stats the stored
    /// path). A trailing separator on a directory or a missing
    /// name stays invalid and is not rewritten by the failed-OK
    /// unchecked assignment.
    #[test]
    fn commit_accepts_trailing_separator_macro_path_spelling() {
        let dir = temp_dir("trailing-sep");
        let mcr = dir.join("ok.mcr");
        fs::write(&mcr, "x").unwrap();
        let p = mcr.to_string_lossy().to_string();
        for spelling in [format!("{p}/"), format!("{p}//"), format!("{p}/.")] {
            let mut e = entry();
            e.enabled = false;
            e.extra.insert("Future".into(), serde_json::json!(1));
            let d = HotkeyDraft {
                path: spelling.clone(),
                vk: 0x59,
                modifier: MOD_CTRL,
                verbatim_path: None,
                verbatim_display: None,
            };
            assert_eq!(d.commit(&mut e), Ok(()), "commit {spelling:?}");
            assert_eq!(e.path, mcr, "stored spelling for {spelling:?}");
            assert!(e.macro_file_exists(), "replay gate for {spelling:?}");
            assert!(!e.enabled, "enabled untouched for {spelling:?}");
            assert_eq!(e.extra.get("Future"), Some(&serde_json::json!(1)));
            assert!(macro_path_valid(&spelling), "helper {spelling:?}");
        }
        // An untouched stored entry spelled with a trailing
        // separator OKs and stores the healed spelling.
        let mut stored = entry();
        stored.path = PathBuf::from(format!("{p}/"));
        let mut target = entry();
        assert_eq!(HotkeyDraft::from_entry(&stored).commit(&mut target), Ok(()));
        assert_eq!(target.path, mcr);
        // Directory / missing names keep the invalid verdict and
        // their exact spelling on the failed-OK assignment.
        for spelling in [
            format!("{}/", dir.display()),
            format!("{}/", dir.join("nope.mcr").display()),
        ] {
            let d = HotkeyDraft {
                path: spelling.clone(),
                vk: 0x59,
                modifier: MOD_CTRL,
                verbatim_path: None,
                verbatim_display: None,
            };
            let mut e = entry();
            assert_eq!(
                d.commit(&mut e),
                Err(INVALID_PATH_MESSAGE),
                "commit {spelling:?}"
            );
            let mut unchecked = entry();
            d.apply_unchecked(&mut unchecked);
            assert_eq!(
                unchecked.path,
                PathBuf::from(&spelling),
                "apply_unchecked {spelling:?}"
            );
            assert!(!macro_path_valid(&spelling), "helper {spelling:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Browse pick / existing entry with a non-UTF-8 name: the field
    /// shows the lossy spelling, but OK (and the failed-OK unchecked
    /// assignment) stores the verbatim file while the text is
    /// untouched; editing the text makes the typed spelling win.
    #[cfg(unix)]
    #[test]
    fn non_utf8_browse_and_edit_commit_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("nonutf8");
        let bad = dir.join(std::ffi::OsString::from_vec(b"bad-\xff.mcr".to_vec()));
        fs::write(&bad, "x").unwrap();

        // Browse: lossy text + verbatim pick.
        let mut e = entry();
        let d = HotkeyDraft {
            path: bad.to_string_lossy().into_owned(),
            verbatim_path: Some(bad.clone()),
            verbatim_display: None,
            vk: 0x59,
            modifier: MOD_CTRL,
        };
        assert_eq!(d.commit(&mut e), Ok(()));
        assert_eq!(e.path, bad);
        assert!(e.macro_file_exists());

        // Editing the existing entry (hotkey-only change): the draft
        // seeds lossy text + verbatim path and commits it back.
        let seeded = HotkeyDraft::from_entry(&e);
        assert_eq!(seeded.path, bad.to_string_lossy());
        assert_eq!(seeded.verbatim_path.as_deref(), Some(bad.as_path()));
        let mut e2 = entry();
        assert_eq!(seeded.commit(&mut e2), Ok(()));
        assert_eq!(e2.path, bad);

        // Failed-OK unchecked assignment keeps the verbatim path too.
        let mut e3 = entry();
        seeded.apply_unchecked(&mut e3);
        assert_eq!(e3.path, bad);

        // Once the user edits the text, the typed spelling wins —
        // the stale verbatim pick must not resurrect.
        let plain = dir.join("plain.mcr");
        fs::write(&plain, "x").unwrap();
        let edited = HotkeyDraft {
            path: plain.to_string_lossy().into_owned(),
            ..seeded
        };
        let mut e4 = entry();
        assert_eq!(edited.commit(&mut e4), Ok(()));
        assert_eq!(e4.path, plain);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Existing entry whose name the single-line field cannot hold
    /// verbatim — a newline/CR in the name (legal on Unix, arrives
    /// via file drop or the store), or a non-UTF-8 name with a
    /// leading space the field normalisation trims: a hotkey-only
    /// edit must commit the entry's own file back, not fail
    /// validation on the mangled spelling (the failed-OK unchecked
    /// assignment then overwrote the stored path with it, so even
    /// Cancel left the entry pointing at a nonexistent file).
    /// Editing the text to a different file still wins.
    #[cfg(unix)]
    #[test]
    fn field_unholdable_entry_path_commits_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("unholdable");
        for name in [
            std::ffi::OsString::from("two\nlines.mcr"),
            std::ffi::OsString::from("carriage\rreturn.mcr"),
            std::ffi::OsString::from_vec(b" \xff.mcr".to_vec()),
        ] {
            let real = dir.join(&name);
            fs::write(&real, "x").unwrap();
            let mut e = entry();
            e.path = real.clone();
            let seeded = HotkeyDraft::from_entry(&e);
            assert_eq!(
                seeded.verbatim_path.as_deref(),
                Some(real.as_path()),
                "seed for {name:?}"
            );
            // The field may hand the text back with the newline
            // already turned into a space (single-line input);
            // either spelling is the untouched entry path.
            for shown in [seeded.path.clone(), seeded.path.replace('\n', " ")] {
                let d = HotkeyDraft {
                    path: shown,
                    ..seeded.clone()
                };
                let mut target = entry();
                assert_eq!(d.commit(&mut target), Ok(()), "commit {name:?}");
                assert_eq!(target.path, real, "commit {name:?}");
                let mut unchecked = entry();
                d.apply_unchecked(&mut unchecked);
                assert_eq!(unchecked.path, real, "apply_unchecked {name:?}");
            }
        }
        // Editing the text to a different existing file wins over
        // the seeded verbatim path.
        let plain = dir.join("plain.mcr");
        fs::write(&plain, "x").unwrap();
        let mut e = entry();
        e.path = dir.join("two\nlines.mcr");
        let edited = HotkeyDraft {
            path: plain.to_string_lossy().into_owned(),
            ..HotkeyDraft::from_entry(&e)
        };
        let mut target = entry();
        assert_eq!(edited.commit(&mut target), Ok(()));
        assert_eq!(target.path, plain);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Stored entry whose spelling the commit's paste healing would
    /// rewrite — a trailing-space / trailing-NBSP file name (drop
    /// and Browse store those verbatim) or a quote-wrapped relative
    /// spelling from the store. While the named file exists the
    /// healing spares the literal spelling, but once it is missing
    /// (deleted, unmounted share) an untouched hotkey-only edit
    /// used to validate against the trimmed/unquoted namesake:
    /// committing onto that different macro when it existed, and
    /// on failed OK overwriting the stored spelling with the
    /// healed one, so even Cancel lost the original path. The
    /// seeded verbatim path must make the untouched edit judge
    /// the entry's own file — invalid while it is missing, and
    /// stored verbatim once it is back.
    #[cfg(unix)]
    #[test]
    fn paste_healed_entry_path_commits_verbatim() {
        let dir = temp_dir("paste-healed");
        for (stored, namesake) in [
            (dir.join("a.mcr "), dir.join("a.mcr")),
            (dir.join("c.mcr\u{a0}"), dir.join("c.mcr")),
            (
                PathBuf::from("\"launcher-entry-namesake.mcr\""),
                dir.join("launcher-entry-namesake.mcr"),
            ),
        ] {
            // Only the healed namesake exists; the entry's own
            // file is missing.
            fs::write(&namesake, "x").unwrap();
            let mut e = entry();
            e.path = stored.clone();
            let seeded = HotkeyDraft::from_entry(&e);
            assert_eq!(
                seeded.verbatim_path.as_deref(),
                Some(stored.as_path()),
                "seed for {stored:?}"
            );
            let mut target = entry();
            assert_eq!(
                seeded.commit(&mut target),
                Err(INVALID_PATH_MESSAGE),
                "commit must not land on the namesake for {stored:?}"
            );
            let mut unchecked = entry();
            seeded.apply_unchecked(&mut unchecked);
            assert_eq!(unchecked.path, stored, "apply_unchecked {stored:?}");
        }
        // The padded file itself present: the untouched edit
        // commits it verbatim, trailing space included.
        let padded = dir.join("a.mcr ");
        fs::write(&padded, "x").unwrap();
        let mut e = entry();
        e.path = padded.clone();
        let mut target = entry();
        assert_eq!(HotkeyDraft::from_entry(&e).commit(&mut target), Ok(()));
        assert_eq!(target.path, padded);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Editing a verbatim-seeded field TO the healed namesake
    /// spelling is an edit, not an untouched field: removing the
    /// trailing space / quote pair the stored spelling carries
    /// (the obvious fix when that file is missing) used to still
    /// validate — and fail OK on — the verbatim spelling, because
    /// both spellings normalise alike; removing a CR likewise
    /// committed the CR file instead of the namesake now shown.
    /// The display spelling captured at seed time distinguishes
    /// the edit, exactly as it already does for Browse seeding.
    #[cfg(unix)]
    #[test]
    fn editing_verbatim_field_to_healed_namesake_wins() {
        let dir = temp_dir("verbatim-edited-namesake");
        let namesake = dir.join("a.mcr");
        fs::write(&namesake, "x").unwrap();
        for stored in [
            // Padded / quoted stored spellings whose own file is
            // missing; only the healed namesake exists.
            dir.join("a.mcr "),
            PathBuf::from(format!("\"{}\"", namesake.display())),
        ] {
            let mut e = entry();
            e.path = stored.clone();
            let mut draft = HotkeyDraft::from_entry(&e);
            assert_eq!(draft.verbatim_path.as_deref(), Some(stored.as_path()));
            // The user edits the field to the namesake spelling.
            draft.path = namesake.to_string_lossy().into_owned();
            let mut target = entry();
            assert_eq!(
                draft.commit(&mut target),
                Ok(()),
                "edited field must validate the namesake for {stored:?}"
            );
            assert_eq!(target.path, namesake, "commit for {stored:?}");
            let mut unchecked = entry();
            draft.apply_unchecked(&mut unchecked);
            assert_eq!(unchecked.path, namesake, "apply_unchecked {stored:?}");
        }
        // CR stored spelling whose file exists, edited to its
        // CR-less namesake: the namesake shown in the field wins.
        let cr = dir.join("carriage\rreturn.mcr");
        let cr_namesake = dir.join("carriagereturn.mcr");
        fs::write(&cr, "x").unwrap();
        fs::write(&cr_namesake, "x").unwrap();
        let mut e = entry();
        e.path = cr.clone();
        let mut draft = HotkeyDraft::from_entry(&e);
        draft.path = cr_namesake.to_string_lossy().into_owned();
        let mut target = entry();
        assert_eq!(draft.commit(&mut target), Ok(()));
        assert_eq!(target.path, cr_namesake);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn browse_initial_dir_matches_getdirectoryname() {
        assert_eq!(browse_initial_dir(""), None);
        assert_eq!(browse_initial_dir("file.mcr"), None);
        let dir = temp_dir("browse-initial");
        let macros = dir.join("macros");
        fs::create_dir_all(&macros).unwrap();
        let file = macros.join("a.mcr");
        assert_eq!(
            browse_initial_dir(&file.to_string_lossy()),
            Some(macros.clone())
        );
        // A quoted/padded paste seeds from the unquoted folder.
        assert_eq!(
            browse_initial_dir(&format!(" \"{}\" ", file.display())),
            Some(macros.clone())
        );
        // NOTE: separator semantics are platform-native like
        // `File.Exists` — a Windows-style "C:\macros\a.mcr" only yields a
        // parent on Windows (on Unix the whole string is one component).
        let _ = fs::remove_dir_all(&dir);
    }

    /// Browse seeding behind a verbatim path whose DIRECTORY the
    /// single-line field cannot hold: the field hands an LF back as
    /// a space (and normalisation drops a CR / trims padding), so
    /// an exact-spelling check missed and the picker seeded from
    /// the mangled text's folder — first Browse from such an entry
    /// and every Browse after picking a file there. The seed must
    /// be the verbatim parent while the field is untouched, and
    /// the typed folder once the text names a different file.
    #[test]
    fn browse_seed_dir_uses_verbatim_parent_for_unholdable_dir() {
        let dir = temp_dir("browse-seed-unholdable");
        let lf_dir = dir.join("two\nlines");
        fs::create_dir_all(&lf_dir).unwrap();
        let lf = lf_dir.join("a.mcr");
        for shown in [
            lf.to_string_lossy().into_owned(),
            // As the single-line field hands it back.
            lf.to_string_lossy().replace('\n', " "),
        ] {
            assert_eq!(
                browse_initial_dir_for_field(&shown, Some(&lf)),
                Some(lf_dir.clone()),
                "shown {shown:?}"
            );
        }
        let cr_dir = dir.join("carriage\rreturn");
        fs::create_dir_all(&cr_dir).unwrap();
        let cr = cr_dir.join("a.mcr");
        for shown in [
            cr.to_string_lossy().into_owned(),
            cr.to_string_lossy().replace('\r', ""),
        ] {
            assert_eq!(
                browse_initial_dir_for_field(&shown, Some(&cr)),
                Some(cr_dir.clone()),
                "shown {shown:?}"
            );
        }
        // Edited text naming a different file seeds from the typed
        // spelling, not the stale verbatim parent.
        let other = dir.join("other");
        fs::create_dir_all(&other).unwrap();
        assert_eq!(
            browse_initial_dir_for_field(&other.join("b.mcr").to_string_lossy(), Some(&lf)),
            Some(other.clone())
        );
        // A bare verbatim file name has no folder to seed.
        let bare = PathBuf::from("two\nlines.mcr");
        assert_eq!(
            browse_initial_dir_for_field("two lines.mcr", Some(&bare)),
            None
        );
        // No verbatim path: the plain field seeding is unchanged.
        assert_eq!(
            browse_initial_dir_for_field(&format!(" \"{}\" ", other.join("b.mcr").display()), None),
            Some(other)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Padded non-UTF-8 directory: the lossy display spelling's
    /// leading space is trimmed by normalisation, so the untouched
    /// field no longer matches it exactly — the seed must still be
    /// the verbatim (byte-exact) parent.
    #[cfg(unix)]
    #[test]
    fn browse_seed_dir_uses_verbatim_parent_for_padded_non_utf8_dir() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("browse-seed-padded-nonutf8");
        let parent = dir.join(std::ffi::OsString::from_vec(b" \xffdir".to_vec()));
        fs::create_dir_all(&parent).unwrap();
        let verbatim = parent.join("a.mcr");
        for shown in [
            verbatim.to_string_lossy().into_owned(),
            // The same display spelling with paste padding around it.
            format!(" {} ", verbatim.to_string_lossy()),
        ] {
            assert_eq!(
                browse_initial_dir_for_field(&shown, Some(&verbatim)),
                Some(parent.clone()),
                "shown {shown:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Launcher edit-dialog Browse seed-after-edit audit: an edit
    /// to a spelling that normalises alike must seed the folder
    /// now in the field, not the verbatim folder captured when
    /// the dialog opened (the main-window edit dialogs already
    /// seed this way). A stored CR directory edited to its
    /// CR-less namesake, and the reverse paste onto an ordinary
    /// entry, both normalise to the stored text.
    #[cfg(unix)]
    #[test]
    fn launcher_edit_browse_seeds_from_edited_field() {
        use std::os::unix::ffi::OsStringExt;
        let dir = temp_dir("browse-seed-launcher-edited");
        let cr_dir = dir.join("carriage\rreturn");
        let namesake = dir.join("carriagereturn");
        let lf_dir = dir.join("two\nlines");
        let plain = dir.join("plain");
        let padded_non_utf8 = dir.join(std::ffi::OsString::from_vec(b" \xffdir".to_vec()));
        for d in [&cr_dir, &namesake, &lf_dir, &plain, &padded_non_utf8] {
            fs::create_dir_all(d).unwrap();
        }

        // Stored CR directory: untouched seeds the verbatim
        // folder, an edit to its CR-less namesake seeds the
        // namesake even though both spellings normalise alike.
        let stored = cr_dir.join("a.mcr");
        let display = stored.to_string_lossy().into_owned();
        let seed = EditBrowseSeed::new(display.clone(), Some(stored.clone()));
        assert_eq!(seed.seed_dir(&display), Some(cr_dir.clone()), "untouched");
        let edited = namesake.join("a.mcr").to_string_lossy().into_owned();
        assert_eq!(
            seed.seed_dir(&edited),
            Some(namesake.clone()),
            "edited to the CR-less namesake"
        );
        // An edit to a plain different folder seeds the typed one.
        let edited = plain.join("b.mcr").to_string_lossy().into_owned();
        assert_eq!(seed.seed_dir(&edited), Some(plain.clone()), "edited plain");

        // Ordinary entry (no verbatim seed): pasting the CR
        // spelling seeds the typed CR folder, not its namesake.
        let seed = EditBrowseSeed::new(edited.clone(), None);
        let pasted = stored.to_string_lossy().into_owned();
        assert_eq!(
            seed.seed_dir(&pasted),
            Some(cr_dir.clone()),
            "pasted CR spelling onto an ordinary entry"
        );

        // Untouched LF / padded non-UTF-8 entries keep the
        // verbatim seed through the field's mangle (LF handed
        // back as a space, padding trimmed by normalisation).
        let lf = lf_dir.join("a.mcr");
        let display = lf.to_string_lossy().into_owned();
        let seed = EditBrowseSeed::new(display.clone(), Some(lf));
        assert_eq!(
            seed.seed_dir(&display.replace('\n', " ")),
            Some(lf_dir.clone()),
            "untouched LF, field-mangled"
        );
        let verbatim = padded_non_utf8.join("a.mcr");
        let display = verbatim.to_string_lossy().into_owned();
        let seed = EditBrowseSeed::new(display.clone(), Some(verbatim));
        assert_eq!(
            seed.seed_dir(&display),
            Some(padded_non_utf8.clone()),
            "untouched padded non-UTF-8"
        );

        // After a Browse pick the display judgement moves with
        // the verbatim path: a second Browse with the field
        // untouched seeds the picked file's real folder (here a
        // CR folder whose display the field handed back with
        // the CR dropped), and editing from there into the
        // namesake folder seeds the namesake. (Editing to the
        // namesake spelling of the picked file itself is the
        // display text verbatim — indistinguishable from
        // untouched, so the verbatim folder wins there, as it
        // does on commit.)
        let mut seed = EditBrowseSeed::new(edited, None);
        let picked = cr_dir.join("picked.mcr");
        let picked_display = picked.to_string_lossy().replace('\r', "");
        seed.record_pick(picked.clone(), picked_display.clone());
        assert_eq!(seed.verbatim_path(), Some(picked.as_path()));
        assert_eq!(
            seed.seed_dir(&picked_display),
            Some(cr_dir.clone()),
            "second Browse after a CR pick, untouched"
        );
        let edited = namesake.join("other.mcr").to_string_lossy().into_owned();
        assert_eq!(
            seed.seed_dir(&edited),
            Some(namesake.clone()),
            "edited into the namesake after a CR pick"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Seed safety: the picker must never be seeded with a folder
    /// that does not exist (a deleted/renamed macro folder, a typed
    /// path under a plain file) — native pickers may refuse such a
    /// starting folder outright, leaving Browse dead. Fall back to
    /// the nearest existing ancestor folder, or to the picker
    /// default when there is none. A field naming a folder itself
    /// (or a trailing-separator spelling) seeds that folder, not
    /// its parent, and a literal leading-space folder that really
    /// exists wins over the paste-trimmed spelling.
    #[test]
    fn browse_seed_dir_falls_back_to_existing_ancestor() {
        let dir = temp_dir("browse-seed-ancestor");
        let macros = dir.join("macros");
        fs::create_dir_all(&macros).unwrap();
        let file = macros.join("a.mcr");
        fs::write(&file, "Keyboard : A : KeyDown\n").unwrap();

        // Existing file: its real parent, quoted/padded paste too.
        assert_eq!(
            browse_initial_dir(&file.to_string_lossy()),
            Some(macros.clone())
        );
        assert_eq!(
            browse_initial_dir(&format!(" \"{}\" ", file.display())),
            Some(macros.clone())
        );
        // Deleted subfolder under an existing folder: the ancestor,
        // never the nonexistent folder itself.
        let gone = macros.join("gone").join("a.mcr");
        assert_eq!(
            browse_initial_dir(&gone.to_string_lossy()),
            Some(macros.clone())
        );
        // Parent component is a plain file: seed its folder.
        let under_file = file.join("a.mcr");
        assert_eq!(
            browse_initial_dir(&under_file.to_string_lossy()),
            Some(macros.clone())
        );
        // No existing ancestor above the root: picker default.
        assert_eq!(browse_initial_dir("/omr-no-such-dir-xyz/a.mcr"), None);
        // The field names a folder itself: seed it, not its parent.
        assert_eq!(
            browse_initial_dir(&macros.to_string_lossy()),
            Some(macros.clone())
        );
        assert_eq!(
            browse_initial_dir(&format!("{}/", macros.display())),
            Some(macros.clone())
        );
        // Trailing-separator spelling of a deleted folder: ancestor.
        assert_eq!(
            browse_initial_dir(&format!("{}/gone/", macros.display())),
            Some(macros.clone())
        );
        // A literal leading-space folder that exists (relative
        // spelling; the file inside need not) seeds verbatim
        // instead of the paste-trimmed namesake.
        let padded = dir.join(" padded");
        fs::create_dir_all(&padded).unwrap();
        let inside = padded.join("a.mcr");
        assert_eq!(
            browse_initial_dir(&inside.to_string_lossy()),
            Some(padded.clone())
        );
        // Verbatim path in a since-deleted CR/LF folder: nearest
        // existing ancestor of the verbatim parent, not the
        // mangled field spelling's folder.
        let lf_gone = macros.join("two\nlines").join("a.mcr");
        let shown = lf_gone.to_string_lossy().replace('\n', " ");
        assert_eq!(
            browse_initial_dir_for_field(&shown, Some(&lf_gone)),
            Some(macros.clone())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_edit_updates_runtime_entry() {
        let dir = temp_dir("commit");
        let mcr = dir.join("ok.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();

        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        let host = Arc::new(platform);
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: vec![entry()],
                start_minimized: true,
            },
            host,
            Box::new(MockHost::new()),
            Settings::default(),
        );

        let draft = HotkeyDraft {
            path: mcr.to_string_lossy().into(),
            vk: 0x59,
            modifier: MOD_CTRL,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(
            commit_edit(&runtime, 0, &draft, &Settings::default()),
            Ok(())
        );
        let entries = runtime.entries();
        assert_eq!(entries[0].vk, 0x59);
        assert_eq!(entries[0].modifier, MOD_CTRL);
        assert!(entries[0].path.ends_with("ok.mcr"));

        // invalid draft leaves the store untouched
        let bad = HotkeyDraft {
            path: "".into(),
            vk: 0x5A,
            modifier: 0,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(
            commit_edit(&runtime, 0, &bad, &Settings::default()),
            Err(INVALID_PATH_MESSAGE)
        );
        assert_eq!(runtime.entries()[0].vk, 0x59);
        // out-of-range index is a no-op like a missing ListViewItem
        assert_eq!(
            commit_edit(&runtime, 99, &draft, &Settings::default()),
            Ok(())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_edit_rejects_duplicate_enabled_chord_but_allows_preexisting() {
        // Registration is first-wins, so editing an enabled entry
        // onto another enabled entry's chord would leave one of
        // them silently dead. The edit must reject (dialog stays
        // open) and leave the store untouched — unless the
        // duplicate was already stored and the chord is untouched,
        // so unrelated edits never wedge the dialog.
        let dir = temp_dir("dup-chord");
        let mcr = dir.join("ok.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();
        let make_runtime = |entries: Vec<HotkeyEntry>| {
            let mut platform = MockHost::new();
            platform.hotkey_registration_ok = true;
            LauncherRuntime::with_hosts(
                LauncherStore {
                    entries,
                    start_minimized: true,
                },
                Arc::new(platform),
                Box::new(MockHost::new()),
                Settings::default(),
            )
        };
        let held = HotkeyEntry {
            vk: 0x58, // X
            modifier: MOD_CTRL,
            path: PathBuf::from(&path),
            enabled: true,
            registered: false,
            extra: Default::default(),
        };

        // Enabled entry moved onto the held chord: reject, untouched.
        let runtime = make_runtime(vec![
            held.clone(),
            HotkeyEntry {
                vk: 0x59, // Y
                ..held.clone()
            },
        ]);
        let onto_held = HotkeyDraft {
            path: path.clone(),
            vk: 0x58,
            modifier: MOD_CTRL,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(
            commit_edit(&runtime, 1, &onto_held, &Settings::default()),
            Err(DUPLICATE_CHORD_MESSAGE)
        );
        assert_eq!(runtime.entries()[1].vk, 0x59);

        // The conflict is reported even when the path is ALSO
        // invalid: the shell sticks draft fields onto the entry on
        // an invalid-path failure, so a path error here would let
        // the conflicting chord be written (and re-registered on
        // Cancel) despite the refusal.
        let onto_held_bad_path = HotkeyDraft {
            path: String::new(),
            ..onto_held.clone()
        };
        assert_eq!(
            commit_edit(&runtime, 1, &onto_held_bad_path, &Settings::default()),
            Err(DUPLICATE_CHORD_MESSAGE)
        );
        assert_eq!(runtime.entries()[1].vk, 0x59);

        // Same key with different modifiers is a different chord.
        let other_mods = HotkeyDraft {
            modifier: MOD_ALT,
            ..onto_held.clone()
        };
        assert_eq!(
            commit_edit(&runtime, 1, &other_mods, &Settings::default()),
            Ok(())
        );
        assert_eq!(runtime.entries()[1].modifier, MOD_ALT);

        // A disabled entry may take the held chord — it is not
        // armed; enabling it is where the conflict is rejected.
        let runtime = make_runtime(vec![
            held.clone(),
            HotkeyEntry {
                vk: 0x59,
                enabled: false,
                ..held.clone()
            },
        ]);
        assert_eq!(
            commit_edit(&runtime, 1, &onto_held, &Settings::default()),
            Ok(())
        );
        assert_eq!(runtime.entries()[1].vk, 0x58);

        // A disabled holder does not block an enabled entry.
        let runtime = make_runtime(vec![
            HotkeyEntry {
                enabled: false,
                ..held.clone()
            },
            HotkeyEntry {
                vk: 0x59,
                ..held.clone()
            },
        ]);
        assert_eq!(
            commit_edit(&runtime, 1, &onto_held, &Settings::default()),
            Ok(())
        );

        // Pre-existing stored duplicate, chord untouched: a
        // path-only edit still saves. Moving that entry onto a
        // third enabled entry's chord is a new conflict: reject.
        let runtime = make_runtime(vec![
            held.clone(),
            held.clone(),
            HotkeyEntry {
                vk: 0x5A, // Z
                ..held.clone()
            },
        ]);
        let path_only = HotkeyDraft {
            path: path.clone(),
            vk: 0x58,
            modifier: MOD_CTRL,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(
            commit_edit(&runtime, 1, &path_only, &Settings::default()),
            Ok(())
        );
        let onto_third = HotkeyDraft {
            vk: 0x5A,
            ..path_only
        };
        assert_eq!(
            commit_edit(&runtime, 1, &onto_third, &Settings::default()),
            Err(DUPLICATE_CHORD_MESSAGE)
        );
        assert_eq!(runtime.entries()[1].vk, 0x58);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_edit_rejects_record_and_step_chords_but_allows_dual_use() {
        // Record / Step-by-step are armed by the recorder whenever
        // its window is open and never by the launcher: an enabled
        // entry edited onto either chord would race the recorder
        // process first-wins — one side silently dead, or the macro
        // launching where Record/step was meant. Play/Pause and
        // Abort-playback stay assignable (idle-launches /
        // playing-pauses-or-aborts), a disabled entry may hold the
        // chord until enabling refuses, and a stored entry already
        // on the chord stays saveable while untouched.
        let dir = temp_dir("main-chord");
        let mcr = dir.join("ok.mcr");
        fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();
        let settings = Settings::default(); // Record Ctrl+R, Step Ctrl+Alt+F10
        let make_runtime = |entries: Vec<HotkeyEntry>| {
            let mut platform = MockHost::new();
            platform.hotkey_registration_ok = true;
            LauncherRuntime::with_hosts(
                LauncherStore {
                    entries,
                    start_minimized: true,
                },
                Arc::new(platform),
                Box::new(MockHost::new()),
                Settings::default(),
            )
        };
        let base = HotkeyEntry {
            vk: 0x58, // X
            modifier: MOD_CTRL,
            path: PathBuf::from(&path),
            enabled: true,
            registered: false,
            extra: Default::default(),
        };
        let draft = |vk, modifier| HotkeyDraft {
            path: path.clone(),
            vk,
            modifier,
            verbatim_path: None,
            verbatim_display: None,
        };

        let runtime = make_runtime(vec![base.clone()]);
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x52, MOD_CTRL), &settings),
            Err(crate::launcher::RECORD_CHORD_CONFLICT_MESSAGE)
        );
        assert_eq!(
            runtime.entries()[0].vk,
            0x58,
            "rejection leaves store untouched"
        );
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x79, MOD_CTRL | MOD_ALT), &settings),
            Err(crate::launcher::STEP_CHORD_CONFLICT_MESSAGE)
        );
        // Conflict precedence over an invalid path, like the
        // duplicate-chord case: a path error would stick the
        // Record chord onto the entry via the failed-OK quirk.
        let record_bad_path = HotkeyDraft {
            path: String::new(),
            ..draft(0x52, MOD_CTRL)
        };
        assert_eq!(
            commit_edit(&runtime, 0, &record_bad_path, &settings),
            Err(crate::launcher::RECORD_CHORD_CONFLICT_MESSAGE)
        );
        assert_eq!(runtime.entries()[0].vk, 0x58);
        // Win+Ctrl+R is a different chord from Ctrl+R.
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x52, MOD_CTRL | MOD_WIN), &settings),
            Ok(())
        );
        // Play/Pause (Ctrl+P) and Abort-playback (Ctrl+Q) dual use.
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x50, MOD_CTRL), &settings),
            Ok(())
        );
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x51, MOD_CTRL), &settings),
            Ok(())
        );

        // Alias spelling: Record on generic Shift (0x10) blocks an
        // entry moved onto left Shift (0xA0), same physical key.
        let mut alias_settings = Settings::default();
        alias_settings.record_key = 0x10;
        alias_settings.record_key_mod = HotkeyModifiers(MOD_CTRL);
        let runtime = make_runtime(vec![base.clone()]);
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0xA0, MOD_CTRL), &alias_settings),
            Err(crate::launcher::RECORD_CHORD_CONFLICT_MESSAGE)
        );

        // Disabled entry may take the Record chord (not armed).
        let runtime = make_runtime(vec![HotkeyEntry {
            enabled: false,
            ..base.clone()
        }]);
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x52, MOD_CTRL), &settings),
            Ok(())
        );

        // Stored entry already on the Record chord: path-only edit
        // saves; moving off and back on rejects.
        let runtime = make_runtime(vec![HotkeyEntry {
            vk: 0x52,
            ..base.clone()
        }]);
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x52, MOD_CTRL), &settings),
            Ok(())
        );
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x58, MOD_CTRL), &settings),
            Ok(())
        );
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x52, MOD_CTRL), &settings),
            Err(crate::launcher::RECORD_CHORD_CONFLICT_MESSAGE)
        );

        // Abort-record moved off the Abort-playback chord (Ctrl+U
        // vs Ctrl+Q): it is no longer the dual-use chord, so an
        // enabled entry on it would hold the chord the recorder
        // arms to stop recording — pressing it would launch the
        // macro mid-recording instead of stopping. Reject like
        // Record; the shared Ctrl+Q spelling above stays allowed,
        // and a stored entry already on Ctrl+U stays saveable
        // while its chord is untouched.
        let mut abort_rec_settings = Settings::default();
        abort_rec_settings.abort_rec_key = 0x55; // U
        abort_rec_settings.abort_rec_key_mod = HotkeyModifiers(MOD_CTRL);
        let runtime = make_runtime(vec![base.clone()]);
        let err =
            commit_edit(&runtime, 0, &draft(0x55, MOD_CTRL), &abort_rec_settings).unwrap_err();
        assert!(err.contains("'Abort record'"), "{err}");
        assert_eq!(
            runtime.entries()[0].vk,
            0x58,
            "rejection leaves store untouched"
        );
        let runtime = make_runtime(vec![HotkeyEntry {
            vk: 0x55,
            ..base.clone()
        }]);
        assert_eq!(
            commit_edit(&runtime, 0, &draft(0x55, MOD_CTRL), &abort_rec_settings),
            Ok(())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_draft_and_apply_roundtrip() {
        let mut store = LauncherStore {
            entries: Vec::new(),
            start_minimized: false,
        };
        let mut settings = Settings {
            hide_play_wnd: true,
            abort_play_key: 0x51,
            abort_play_key_mod: HotkeyModifiers::CONTROL | HotkeyModifiers::WIN,
            ..Default::default()
        };

        let draft = settings_draft(&store, &settings, true);
        assert!(draft.auto_start);
        assert!(!draft.start_minimized);
        assert!(draft.hide_play_wnd);
        assert_eq!(draft.abort_play_key, 0x51);
        assert_eq!(draft.abort_play_key_mod, MOD_CTRL | MOD_WIN); // Win kept on load

        // btnOk_Click write side
        let mut auto = LauncherSettingsStore::default();
        let draft2 = LauncherSettingsDraft {
            auto_start: false,
            start_minimized: true,
            hide_play_wnd: false,
            abort_play_key: 0x70,
            abort_play_key_mod: MOD_ALT | MOD_SHIFT | MOD_WIN,
        };
        apply_settings_draft(&mut store, &mut settings, &mut auto, &draft2);
        assert!(!auto.auto_start);
        assert!(store.start_minimized);
        assert!(!settings.hide_play_wnd);
        assert_eq!(settings.abort_play_key, 0x70);
        assert_eq!(
            settings.abort_play_key_mod,
            HotkeyModifiers::ALT | HotkeyModifiers::SHIFT | HotkeyModifiers::WIN
        );
        assert_eq!(store.entries.len(), 0);
        assert!(store.entries.len() <= MAX_HOTKEYS);
    }

    #[test]
    fn settings_commit_resolves_unchanged_fields_from_current_state() {
        // A foreign writer edits every value while the dialog is
        // open. Fields the user did not touch must commit the
        // current state, not the stale seed the draft still
        // carries; fields the user changed commit the draft.
        let seed = LauncherSettingsDraft {
            auto_start: false,
            start_minimized: true,
            hide_play_wnd: false,
            abort_play_key: 0x51,
            abort_play_key_mod: MOD_CTRL,
        };
        let current = Settings {
            hide_play_wnd: true,
            abort_play_key: 0x70,
            abort_play_key_mod: HotkeyModifiers::ALT,
            ..Default::default()
        };
        // Untouched draft: everything resolves to current state.
        let resolved = resolve_settings_commit(&seed, &seed, &current, true);
        assert!(resolved.auto_start);
        assert!(resolved.hide_play_wnd);
        assert_eq!(resolved.abort_play_key, 0x70);
        assert_eq!(resolved.abort_play_key_mod, MOD_ALT);
        // StartMinimized has no current-state input here: the
        // launcher.json merge owns it, so an untouched field
        // passes the seed through for the merge to defer to disk.
        assert!(resolved.start_minimized);

        // Changed fields win over the foreign state; untouched
        // ones still defer.
        let draft = LauncherSettingsDraft {
            auto_start: true,
            hide_play_wnd: true,
            ..seed.clone()
        };
        let resolved = resolve_settings_commit(&seed, &draft, &current, false);
        assert!(resolved.auto_start, "changed AutoStart commits the draft");
        assert!(resolved.hide_play_wnd);
        assert_eq!(resolved.abort_play_key, 0x70, "untouched abort defers");
    }

    #[test]
    fn settings_validate_rejects_abort_equal_to_pause() {
        // The launcher dialog edits only the abort chord, but the
        // engine arms it alongside the stored Play/Pause chord and
        // registration is first-wins (abort first) — an identical
        // chord silently killed pause/resume/restart-by-hotkey for
        // every launcher playback. The main Settings dialog already
        // rejects this pair; the launcher OK must too, with the
        // same message.
        let settings = Settings::default(); // pause = Ctrl+P, abort = Ctrl+Q
        let mut draft = LauncherSettingsDraft {
            abort_play_key: settings.pause_play_key,
            abort_play_key_mod: MOD_CTRL,
            ..Default::default()
        };
        assert_eq!(
            validate_settings_draft(&draft, &settings),
            Err(ABORT_PAUSE_CONFLICT_MESSAGE)
        );
        // Same vk, different modifiers is a different chord.
        draft.abort_play_key_mod = MOD_ALT;
        assert_eq!(validate_settings_draft(&draft, &settings), Ok(()));
        // The stored default abort chord passes, of course.
        draft.abort_play_key = settings.abort_play_key;
        draft.abort_play_key_mod = MOD_CTRL;
        assert_eq!(validate_settings_draft(&draft, &settings), Ok(()));
        // Unbound abort (Backspace/Delete, or a modifier-only
        // capture leaving vk=0 with mods set) never conflicts —
        // registration skips vk=0, even when Play/Pause is unbound
        // with the same modifiers.
        let unbound_pause = Settings {
            pause_play_key: 0,
            ..Settings::default()
        };
        draft.abort_play_key = 0;
        draft.abort_play_key_mod = MOD_CTRL;
        assert_eq!(validate_settings_draft(&draft, &unbound_pause), Ok(()));
        // Out-of-range VKs sanitize to unbound instead of comparing
        // (and storing) garbage.
        draft.abort_play_key = 999_999;
        assert_eq!(validate_settings_draft(&draft, &settings), Ok(()));
        // Win is part of the chord: Win+Ctrl abort duplicates a
        // Win+Ctrl Play/Pause, but plain Ctrl abort next to it (and
        // Win+Ctrl abort next to plain Ctrl Play/Pause) is distinct.
        let win_pause = Settings {
            pause_play_key_mod: HotkeyModifiers::CONTROL | HotkeyModifiers::WIN,
            ..Settings::default()
        };
        draft.abort_play_key = win_pause.pause_play_key;
        draft.abort_play_key_mod = MOD_CTRL | MOD_WIN;
        assert_eq!(
            validate_settings_draft(&draft, &win_pause),
            Err(ABORT_PAUSE_CONFLICT_MESSAGE)
        );
        draft.abort_play_key_mod = MOD_CTRL;
        assert_eq!(validate_settings_draft(&draft, &win_pause), Ok(()));
        draft.abort_play_key_mod = MOD_CTRL | MOD_WIN;
        assert_eq!(validate_settings_draft(&draft, &settings), Ok(()));
        // Garbage abort VKs also seed/commit as unbound, so the
        // displayed "None" is what an OK stores.
        let garbage = Settings {
            abort_play_key: -5,
            ..Settings::default()
        };
        let store = LauncherStore {
            entries: Vec::new(),
            start_minimized: true,
        };
        assert_eq!(settings_draft(&store, &garbage, false).abort_play_key, 0);
        let mut store = store;
        let mut applied = Settings::default();
        let mut auto = LauncherSettingsStore::default();
        apply_settings_draft(
            &mut store,
            &mut applied,
            &mut auto,
            &LauncherSettingsDraft {
                abort_play_key: 999_999,
                ..Default::default()
            },
        );
        assert_eq!(applied.abort_play_key, 0);
    }

    #[test]
    fn settings_validate_allows_preexisting_abort_pause_conflict_until_changed() {
        // A stored abort chord that already equals Play/Pause
        // (hand-edited / older version) must not wedge the
        // launcher Settings dialog: OK with the chord untouched
        // passes so unrelated edits save. Changing the abort
        // chord onto Play/Pause still rejects.
        let preexisting = Settings {
            abort_play_key: Settings::default().pause_play_key,
            abort_play_key_mod: HotkeyModifiers::CONTROL,
            ..Settings::default()
        };
        let draft = LauncherSettingsDraft {
            abort_play_key: preexisting.abort_play_key,
            abort_play_key_mod: MOD_CTRL,
            ..Default::default()
        };
        assert_eq!(validate_settings_draft(&draft, &preexisting), Ok(()));

        // Stored abort elsewhere, draft moved onto Play/Pause.
        let stored = Settings {
            abort_play_key: 0x51,
            abort_play_key_mod: HotkeyModifiers::ALT,
            ..Settings::default()
        };
        let moved = LauncherSettingsDraft {
            abort_play_key: stored.pause_play_key,
            abort_play_key_mod: MOD_CTRL,
            ..Default::default()
        };
        assert_eq!(
            validate_settings_draft(&moved, &stored),
            Err(ABORT_PAUSE_CONFLICT_MESSAGE)
        );
    }

    #[test]
    fn alias_vk_chords_conflict_like_exact_duplicates() {
        // Alias VK spellings (generic vs left-hand modifiers,
        // Print vs Snapshot) grab the same physical key on the
        // Linux/macOS backends, so both launcher checks must treat
        // them as the same chord as an exact duplicate.
        // Abort moved onto the alias of Play/Pause rejects.
        let settings = Settings {
            pause_play_key: 0x2C, // Snapshot
            pause_play_key_mod: HotkeyModifiers::CONTROL,
            ..Settings::default()
        };
        let draft = LauncherSettingsDraft {
            abort_play_key: 0x2A, // Print — same key
            abort_play_key_mod: MOD_CTRL,
            ..Default::default()
        };
        assert_eq!(
            validate_settings_draft(&draft, &settings),
            Err(ABORT_PAUSE_CONFLICT_MESSAGE)
        );
        // A stored alias pair left untouched still passes.
        let preexisting = Settings {
            abort_play_key: 0x2A,
            abort_play_key_mod: HotkeyModifiers::CONTROL,
            ..settings.clone()
        };
        assert_eq!(validate_settings_draft(&draft, &preexisting), Ok(()));

        // Respelling the stored abort chord to Play/Pause's own
        // spelling arms the identical chord, so the pre-existing
        // exemption still applies.
        let mut respelled = draft.clone();
        respelled.abort_play_key = 0x2C;
        assert_eq!(validate_settings_draft(&respelled, &preexisting), Ok(()));

        // Editing an enabled entry onto another enabled entry's
        // alias chord rejects as a duplicate.
        let current = HotkeyEntry {
            vk: 0x59,
            modifier: MOD_CTRL,
            path: "a.mcr".into(),
            enabled: true,
            registered: false,
            extra: Default::default(),
        };
        let holder = HotkeyEntry {
            vk: 0x11, // generic Control
            ..current.clone()
        };
        let onto_alias = HotkeyDraft {
            path: "a.mcr".into(),
            vk: 0xA2, // left Control — same key
            modifier: MOD_CTRL,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(
            validate_no_duplicate_chord(&current, &onto_alias, [&holder]),
            Err(DUPLICATE_CHORD_MESSAGE)
        );
        // Right-hand variant is a distinct key.
        let onto_right = HotkeyDraft {
            vk: 0xA3,
            ..onto_alias.clone()
        };
        assert_eq!(
            validate_no_duplicate_chord(&current, &onto_right, [&holder]),
            Ok(())
        );
        // Win is part of the chord: editing onto another entry's
        // Win+Ctrl chord rejects, plain Ctrl next to it does not.
        let win_holder = HotkeyEntry {
            vk: 0x58,
            modifier: MOD_CTRL | MOD_WIN,
            ..current.clone()
        };
        let onto_win = HotkeyDraft {
            path: "a.mcr".into(),
            vk: 0x58,
            modifier: MOD_CTRL | MOD_WIN,
            verbatim_path: None,
            verbatim_display: None,
        };
        assert_eq!(
            validate_no_duplicate_chord(&current, &onto_win, [&win_holder]),
            Err(DUPLICATE_CHORD_MESSAGE)
        );
        let onto_plain = HotkeyDraft {
            modifier: MOD_CTRL,
            ..onto_win.clone()
        };
        assert_eq!(
            validate_no_duplicate_chord(&current, &onto_plain, [&win_holder]),
            Ok(())
        );
    }

    #[test]
    fn launcher_settings_store_roundtrip() {
        let dir = temp_dir("store");
        let path = dir.join("launcher_settings.json");
        let mut store = LauncherSettingsStore::default();
        assert!(!store.auto_start);
        store.auto_start = true;
        save_launcher_settings_to(&path, &store).unwrap();
        assert_eq!(load_launcher_settings_from(&path), store);

        // missing + corrupt fall back to default (auto_start = false)
        assert_eq!(
            load_launcher_settings_from(&dir.join("nope.json")),
            LauncherSettingsStore::default()
        );
        fs::write(&path, "{bad").unwrap();
        assert_eq!(
            load_launcher_settings_from(&path),
            LauncherSettingsStore::default()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed Settings OK must not partially commit: steps that
    /// already persisted roll back (newest first) so Cancel after
    /// the error really discards, and the error says so instead of
    /// naming a half-saved state the user cannot undo.
    #[test]
    fn settings_commit_rolls_back_earlier_steps_on_failure() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let log: Rc<RefCell<Vec<&'static str>>> = Rc::default();
        let step = |name: &'static str, fail: bool| -> CommitStep {
            let apply_log = Rc::clone(&log);
            let rollback_log = Rc::clone(&log);
            (
                name,
                Box::new(move || {
                    apply_log.borrow_mut().push(name);
                    if fail {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
                    } else {
                        Ok(())
                    }
                }),
                Box::new(move || {
                    rollback_log.borrow_mut().push(match name {
                        "settings.json" => "undo settings.json",
                        "launcher.json" => "undo launcher.json",
                        _ => "undo other",
                    });
                    Ok(())
                }),
            )
        };
        let err = run_commit_steps(vec![
            step("settings.json", false),
            step("launcher.json", false),
            step("autostart registration", true),
        ])
        .unwrap_err();
        assert_eq!(
            *log.borrow(),
            [
                "settings.json",
                "launcher.json",
                "autostart registration",
                "undo launcher.json",
                "undo settings.json"
            ]
        );
        let msg = err.to_string();
        assert!(msg.contains("autostart registration failed"), "{msg}");
        assert!(msg.contains("rolled back"), "{msg}");
        assert!(!msg.contains("already saved"), "{msg}");
    }

    /// When a rollback itself fails the error must name what is
    /// still saved — claiming a clean discard would be a lie.
    #[test]
    fn settings_commit_reports_failed_rollback() {
        let steps: Vec<CommitStep> = vec![
            (
                "settings.json",
                Box::new(|| Ok(())),
                Box::new(|| Err(io::Error::new(io::ErrorKind::PermissionDenied, "ro"))),
            ),
            (
                "autostart registration",
                Box::new(|| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))),
                Box::new(|| Ok(())),
            ),
        ];
        let msg = run_commit_steps(steps).unwrap_err().to_string();
        assert!(msg.contains("autostart registration failed"), "{msg}");
        assert!(msg.contains("could not be rolled back"), "{msg}");
        assert!(msg.contains("settings.json"), "{msg}");
    }

    /// Success applies every step and rolls nothing back; a
    /// first-step failure has nothing to roll back.
    #[test]
    fn settings_commit_success_and_first_step_failure() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let rolled_back: Rc<RefCell<bool>> = Rc::default();
        let flag = Rc::clone(&rolled_back);
        run_commit_steps(vec![(
            "settings.json",
            Box::new(|| Ok(())),
            Box::new(move || {
                *flag.borrow_mut() = true;
                Ok(())
            }),
        )])
        .unwrap();
        assert!(!*rolled_back.borrow());

        let msg = run_commit_steps(vec![(
            "settings.json",
            Box::new(|| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))),
            Box::new(|| Ok(())),
        )])
        .unwrap_err()
        .to_string();
        assert!(msg.contains("settings.json failed"), "{msg}");
        assert!(!msg.contains("rolled back"), "{msg}");
    }

    /// U7: Linux autostart writes a real XDG `.desktop` entry and
    /// removing it is idempotent; Exec quoting follows APP-1 rules.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_desktop_entry_roundtrip() {
        let dir = temp_dir("autostart");
        let data_dir = dir.join("data");
        let exe = Path::new("/opt/My Apps/openrecorder-launcher");
        apply_auto_start_linux_in(&dir, Some(&data_dir), exe, true).unwrap();
        let text = fs::read_to_string(dir.join(AUTOSTART_DESKTOP_FILE)).unwrap();
        assert!(text.contains("[Desktop Entry]\n"));
        assert!(text.contains("Type=Application\n"));
        assert!(text.contains("Exec=\"/opt/My Apps/openrecorder-launcher\"\n"));
        assert!(text.contains("X-GNOME-Autostart-enabled=true\n"));
        // Icon points at the embedded PNG installed under the data
        // home — a real file, not a build-machine/sibling path.
        let icon_path = data_dir.join(AUTOSTART_ICON_REL_PATH);
        assert!(text.contains(&format!("Icon={}\n", icon_path.display())));
        let icon_bytes = fs::read(&icon_path).unwrap();
        assert_eq!(&icon_bytes[..8], b"\x89PNG\r\n\x1a\n");
        // plain path stays unquoted; % is escaped per spec
        assert_eq!(
            autostart_exec_value(Path::new("/usr/bin/openrecorder-launcher")),
            "/usr/bin/openrecorder-launcher"
        );
        assert_eq!(
            autostart_exec_value(Path::new("/opt/100%/launcher")),
            "/opt/100%%/launcher"
        );
        // Reserved chars quote; `"`/`$` take the double-escape the
        // keyfile+Exec layers expect.
        assert_eq!(
            autostart_exec_value(Path::new("/opt/a\"b$c/launcher")),
            "\"/opt/a\\\\\"b\\\\$c/launcher\""
        );
        // `=` and brackets/braces are not in the spec's reserved
        // list, but an unquoted `=` in the program path is
        // prohibited there (assignment-style parsers misread it)
        // and unquoted `[`/`]`/`{`/`}` undergo shell
        // pathname/brace expansion in launchers that present
        // the line to a shell: `/opt/app[1]/…` expanded to a
        // sibling `/opt/app1/…` and launched the wrong program
        // at login. Each one alone forces quoting.
        assert_eq!(
            autostart_exec_value(Path::new("/opt/app=v2/launcher")),
            "\"/opt/app=v2/launcher\""
        );
        assert_eq!(
            autostart_exec_value(Path::new("/opt/app[1]/launcher")),
            "\"/opt/app[1]/launcher\""
        );
        assert_eq!(
            autostart_exec_value(Path::new("/opt/app{old,new}/launcher")),
            "\"/opt/app{old,new}/launcher\""
        );
        for c in ['=', '[', ']', '{', '}'] {
            let exe = format!("/opt/a{c}b/launcher");
            assert_eq!(
                autostart_exec_value(Path::new(&exe)),
                format!("\"{exe}\""),
                "{exe:?}"
            );
        }
        // Newline/tab/CR take the keyfile escapes (a raw newline
        // would split the entry and inject keys); other control
        // characters force quoting (some Exec parsers split
        // arguments on vertical tab / form feed) and stay
        // literal inside the quotes.
        assert_eq!(
            autostart_exec_value(Path::new("/opt/a\nb\tc\rd/launcher")),
            "\"/opt/a\\nb\\tc\\rd/launcher\""
        );
        assert_eq!(
            autostart_exec_value(Path::new("/opt/a\u{b}b\u{c}c\u{1b}d\u{7f}e/launcher")),
            "\"/opt/a\u{b}b\u{c}c\u{1b}d\u{7f}e/launcher\""
        );
        for c in ['\u{b}', '\u{c}', '\u{1b}', '\u{7f}'] {
            let exe = format!("/opt/a{c}b/launcher");
            assert_eq!(
                autostart_exec_value(Path::new(&exe)),
                format!("\"{exe}\""),
                "{exe:?}"
            );
        }
        apply_auto_start_linux_in(&dir, Some(&data_dir), exe, false).unwrap();
        assert!(!dir.join(AUTOSTART_DESKTOP_FILE).exists());
        assert!(!icon_path.exists(), "installed icon removed with entry");
        // disable when absent is not an error
        apply_auto_start_linux_in(&dir, Some(&data_dir), exe, false).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Child half of
    /// [`linux_autostart_survives_extreme_umask`]: runs only when
    /// the parent test re-execs this binary with the root
    /// directory and umask in the environment (umask is
    /// process-wide, so setting it in-process would race the
    /// parallel tests).
    #[cfg(target_os = "linux")]
    #[test]
    fn extreme_umask_autostart_child() {
        let (Ok(root), Ok(mask)) = (
            std::env::var("OMR_UI_AUTOSTART_UMASK_CHILD_DIR"),
            std::env::var("OMR_UI_AUTOSTART_UMASK_CHILD_MASK"),
        ) else {
            return;
        };
        extern "C" {
            fn umask(mask: u32) -> u32;
        }
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { umask(mask) };
        let root = Path::new(&root);
        apply_auto_start_linux_in(
            &root.join("config").join("autostart"),
            Some(&root.join("data")),
            Path::new("/usr/bin/openrecorder-launcher"),
            true,
        )
        .unwrap();
    }

    /// The shared dirs autostart creates (the XDG `autostart`
    /// dir and the icon theme chain under the data home) used
    /// plain `create_dir_all`: under an extreme umask (`0777`,
    /// or `0277` stripping owner write) they were minted
    /// `0000`/`0500`, the entry write failed (the best-effort
    /// icon silently skipped), and every later launch kept
    /// failing the same way — `create_dir_all` no-ops on the
    /// existing unwritable dirs even once the umask is sane
    /// again, so autostart stayed broken until the user
    /// chmod-ed by hand. A directory autostart creates must
    /// land with owner `rwx` restored, its group/other bits
    /// exactly as the umask left them (mask `0200` keeps
    /// `0777`).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = temp_dir("autostart-extreme-umask");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for mask in [0o777u32, 0o277, 0o200] {
            let case = root.join(format!("mask-{mask:o}"));
            fs::create_dir_all(&case).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "launcher_dialogs::tests::extreme_umask_autostart_child",
                    "--nocapture",
                ])
                .env("OMR_UI_AUTOSTART_UMASK_CHILD_DIR", &case)
                .env("OMR_UI_AUTOSTART_UMASK_CHILD_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "autostart under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let data = case.join("data");
            let created = [
                case.join("config"),
                case.join("config/autostart"),
                data.clone(),
                data.join("icons"),
                data.join("icons/hicolor"),
                data.join("icons/hicolor/128x128"),
                data.join("icons/hicolor/128x128/apps"),
            ];
            for dir in &created {
                assert_eq!(
                    mode(dir),
                    (0o777 & !mask) | 0o700,
                    "created dir {} under umask {mask:o}",
                    dir.display()
                );
            }
            assert!(case
                .join("config/autostart")
                .join(AUTOSTART_DESKTOP_FILE)
                .exists());
            assert!(
                data.join(AUTOSTART_ICON_REL_PATH).exists(),
                "icon under {mask:o}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// Disabling autostart in GNOME keeps the entry file and flips
    /// `X-GNOME-Autostart-enabled` to false (spec masking uses
    /// `Hidden=true`): the probe must report disabled, or the
    /// checkbox lies checked and an unrelated Settings OK rewrites
    /// the entry enabled again.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_probe_honours_desktop_disabled_entry() {
        let dir = temp_dir("autostart-probe");
        let exe = Path::new("/usr/bin/openrecorder-launcher");
        assert!(!auto_start_probe_in(&dir), "no entry -> not registered");
        apply_auto_start_linux_in(&dir, None, exe, true).unwrap();
        assert!(auto_start_probe_in(&dir), "fresh entry -> registered");

        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        let text = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            text.replace(
                "X-GNOME-Autostart-enabled=true",
                "X-GNOME-Autostart-enabled=false",
            ),
        )
        .unwrap();
        assert!(
            !auto_start_probe_in(&dir),
            "GNOME-disabled entry must probe disabled"
        );

        fs::write(&path, format!("{text}Hidden=true\n")).unwrap();
        assert!(
            !auto_start_probe_in(&dir),
            "Hidden=true masks the entry entirely"
        );

        // Keys outside [Desktop Entry] don't count.
        fs::write(&path, format!("{text}[Desktop Action x]\nHidden=true\n")).unwrap();
        assert!(auto_start_probe_in(&dir));

        // Duplicate keys: GLib keeps the last value, probe must too.
        fs::write(&path, format!("{text}Hidden=true\nHidden=false\n")).unwrap();
        assert!(auto_start_probe_in(&dir), "last Hidden=false wins");
        fs::write(
            &path,
            format!("{text}X-GNOME-Autostart-enabled=false\nX-GNOME-Autostart-enabled=true\n"),
        )
        .unwrap();
        assert!(auto_start_probe_in(&dir), "last enabled=true wins");
        fs::write(&path, format!("{text}Hidden=false\nHidden=true\n")).unwrap();
        assert!(!auto_start_probe_in(&dir), "last Hidden=true wins");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A data home containing a newline/backslash must not break
    /// out of the `Icon=` line and inject keys into the entry.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_icon_path_is_escaped() {
        let text = autostart_desktop_entry_text(
            Path::new("/usr/bin/openrecorder-launcher"),
            Some(Path::new("/home/u/a\\b\nHidden=true/icon.png")),
        );
        assert!(text.contains("Icon=/home/u/a\\\\b\\nHidden=true/icon.png\n"));
        assert!(
            autostart_entry_enabled(&text),
            "injected Hidden=true must stay inside the Icon value"
        );
    }

    /// A literal backslash in the exe path needs FOUR backslashes
    /// in the file: the keyfile layer halves them to the `\\` the
    /// Exec quoting layer then reads as one backslash. Writing two
    /// collapsed `\\` in a directory name to `\`, and left `\"`
    /// (backslash before a quote) an invalid keyfile escape that
    /// makes the desktop reject the whole entry. Every exotic
    /// path the writer emits must read back as itself through
    /// the entry reader, and a non-UTF-8 exe path must be refused
    /// before anything is written rather than registered lossy.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_exec_backslash_roundtrip_and_non_utf8() {
        assert_eq!(
            autostart_exec_value(Path::new(r"/opt/a\b/launcher")),
            r#""/opt/a\\\\b/launcher""#
        );
        assert_eq!(
            autostart_exec_value(Path::new(r"/opt/a\\b/launcher")),
            r#""/opt/a\\\\\\\\b/launcher""#
        );
        assert_eq!(
            autostart_exec_value(Path::new(r"/opt/a\")),
            r#""/opt/a\\\\""#
        );
        for exe in [
            r"/opt/a\b/launcher",
            r"/opt/a\\b/launcher",
            "/opt/a\"b$c`d/launcher",
            "/opt/100% sure/launcher",
            "/opt/a\nb\tc\rd/launcher",
            "/opt/My Apps/launcher",
            "/opt/app=v2/launcher",
            "/opt/app[1]/launcher",
            "/opt/app{old,new}/launcher",
            "/opt/a\u{b}b\u{c}c\u{1b}d\u{7f}e/launcher",
            "/opt/a\nHidden=true/launcher",
        ] {
            let text = autostart_desktop_entry_text(Path::new(exe), None);
            let target = autostart_entry_exec_value(&text).and_then(|value| {
                autostart_exec_target(&value, &AutostartExecExpansion::default()).program()
            });
            assert_eq!(target.as_deref(), Some(Path::new(exe)), "{exe:?}");
        }

        // A newline in the exe path stays escaped inside the
        // `Exec=` value: it must not break out of the line and
        // inject a `Hidden=true` key disabling the entry.
        let text = autostart_desktop_entry_text(Path::new("/opt/a\nHidden=true/launcher"), None);
        assert!(
            text.contains("Exec=\"/opt/a\\nHidden=true/launcher\"\n"),
            "{text}"
        );
        assert!(
            autostart_entry_enabled(&text),
            "injected Hidden=true must stay inside the Exec value"
        );

        // Non-UTF-8 exe: refuse before writing entry or icon; a
        // lossy U+FFFD path would silently launch nothing.
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir("autostart-nonutf8");
        let data_dir = dir.join("data");
        let exe = Path::new(std::ffi::OsStr::from_bytes(b"/opt/bad-\xff/launcher"));
        assert!(apply_auto_start_linux_in(&dir, Some(&data_dir), exe, true).is_err());
        assert!(!dir.join(AUTOSTART_DESKTOP_FILE).exists());
        assert!(!data_dir.join(AUTOSTART_ICON_REL_PATH).exists());
        // Disabling still works whatever the exe path looks like.
        apply_auto_start_linux_in(&dir, Some(&data_dir), exe, false).unwrap();

        // A non-UTF-8 icon path is omitted, never written lossy;
        // leading/trailing spaces survive via the `\s` escape.
        let icon = Path::new(std::ffi::OsStr::from_bytes(b"/home/\xff/icon.png"));
        let text = autostart_desktop_entry_text(Path::new("/usr/bin/launcher"), Some(icon));
        assert!(!text.contains("Icon="), "{text}");
        let text = autostart_desktop_entry_text(
            Path::new("/usr/bin/launcher"),
            Some(Path::new(" /home/u/icon.png ")),
        );
        assert!(text.contains("Icon=\\s/home/u/icon.png\\s\n"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Turning the entry off in Task Manager's Startup tab leaves
    /// the Run value and writes a StartupApproved record whose
    /// first byte is odd (0x03 + disable time); even (0x02) is
    /// enabled. The probe must report the disabled record, or the
    /// checkbox lies checked for an entry Explorer won't run.
    #[test]
    fn windows_startup_approved_disabled_byte() {
        assert!(!startup_approved_disabled(&[]));
        assert!(!startup_approved_disabled(&[0x02; 12]));
        assert!(!startup_approved_disabled(&[0x04, 0, 0, 0]));
        assert!(!startup_approved_disabled(&[0x06, 0, 0, 0]));
        assert!(startup_approved_disabled(&[0x03, 0, 0, 0, 1, 2, 3, 4]));
        assert!(startup_approved_disabled(&[0x01]));
        assert!(startup_approved_disabled(&[0x07, 0, 0, 0]));
    }

    /// `launchctl disable` keeps the plist and records the override
    /// outside it; `print-disabled` lists enabled overrides too, so
    /// only an exact disabled line for our label counts.
    #[test]
    fn macos_launchd_override_disabled_line() {
        let label = AUTOSTART_LABEL;
        let disabled = format!(
            "disabled services = {{\n\t\"com.example.other\" => enabled\n\t\"{label}\" => disabled\n}}\n"
        );
        assert!(launchd_override_disabled(&disabled, label));
        // Older releases print true/false instead of disabled/enabled.
        assert!(launchd_override_disabled(
            &format!("\t\"{label}\" => true\n"),
            label
        ));
        assert!(!launchd_override_disabled(
            &format!("\t\"{label}\" => enabled\n"),
            label
        ));
        assert!(!launchd_override_disabled(
            &format!("\t\"{label}\" => false\n"),
            label
        ));
        // No record: follows the plist (enabled). A different
        // label's disabled record must not count, nor a prefix.
        assert!(!launchd_override_disabled(
            "disabled services = {\n}\n",
            label
        ));
        assert!(!launchd_override_disabled(
            &format!("\t\"{label} 2\" => disabled\n"),
            label
        ));
    }

    /// The `launchctl` calls behind the autostart probe/commit run
    /// synchronously on the UI thread: a wedged helper must time
    /// out (unknown verdict) instead of hanging the Settings
    /// dialog/save, and a spewing listing must not be retained
    /// whole or parsed as complete. Normal runs keep their exact
    /// status and output. Stand-in `/bin/sh` scripts keep every
    /// case fast even when the bound is missing.
    #[cfg(unix)]
    #[test]
    fn launchctl_run_is_time_and_output_bounded() {
        use std::time::{Duration, Instant};
        // Normal run: status and stdout preserved verbatim.
        let run = run_launchctl(
            "/bin/sh",
            &["-c", "printf 'line\\n'; exit 3"],
            Duration::from_secs(5),
            4096,
        )
        .unwrap()
        .expect("fast helper finishes");
        assert_eq!(run.status.code(), Some(3));
        assert_eq!(run.stdout, b"line\n");
        assert!(run.stdout_complete);
        // Wedged helper: unknown verdict well before it would exit.
        let started = Instant::now();
        let run = run_launchctl(
            "/bin/sh",
            &["-c", "sleep 2"],
            Duration::from_millis(100),
            4096,
        )
        .unwrap();
        assert!(run.is_none(), "wedged helper must time out");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "timeout took {:?}",
            started.elapsed()
        );
        // Spewing helper: retention capped, listing not complete,
        // and draining past the cap must not deadlock the helper.
        let run = run_launchctl(
            "/bin/sh",
            &["-c", "dd if=/dev/zero bs=1024 count=200 2>/dev/null"],
            Duration::from_secs(5),
            4096,
        )
        .unwrap()
        .expect("spewing helper finishes");
        assert!(run.status.success());
        assert!(run.stdout.len() <= 4096, "retained {}", run.stdout.len());
        assert!(!run.stdout_complete);
        // Spawn failure stays an error (the enable caller
        // propagates it, the probe reads it as unknown).
        assert!(run_launchctl(
            "/nonexistent/launchctl-stand-in",
            &[],
            Duration::from_secs(5),
            4096,
        )
        .is_err());
    }

    /// A hand-edited plist with `<key>Disabled</key><true/>` never
    /// loads, override or not; our own plist has no such key.
    #[test]
    fn macos_launch_agent_plist_disabled_key() {
        assert!(launch_agent_plist_disabled(
            "<dict><key>Disabled</key><true/></dict>"
        ));
        assert!(launch_agent_plist_disabled(
            "<key>Disabled</key>\n  <true />"
        ));
        assert!(!launch_agent_plist_disabled("<key>Disabled</key><false/>"));
        assert!(!launch_agent_plist_disabled("<key>RunAtLoad</key><true/>"));
    }

    /// Probe composition pin: an entry that still exists (Run value
    /// / plist present) but was turned off outside the app —
    /// Task Manager StartupApproved 0x03, `launchctl disable`
    /// override, or plist `Disabled` — probes OFF, so the checkbox
    /// does not lie checked and the stale-entry self-heal (which
    /// requires probe-on) never re-enables it at startup. No
    /// disable record, an enabled record, and unknown override
    /// state all probe ON for a registered entry.
    #[test]
    fn autostart_probe_composition_honours_os_disabled_state() {
        // Windows: Run value bytes are UTF-16LE of the quoted exe.
        let run: &[u8] = b"\"\0C\0:\0\\\0l\0a\0u\0n\0c\0h\0e\0r\0.\0e\0x\0e\0\"\0\0\0";
        let approved_disabled: &[u8] = &[0x03, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0];
        let approved_enabled: &[u8] = &[0x02; 12];
        assert!(!windows_auto_start_probe_value(
            Some(run),
            Some(approved_disabled)
        ));
        assert!(windows_auto_start_probe_value(
            Some(run),
            Some(approved_enabled)
        ));
        assert!(windows_auto_start_probe_value(Some(run), None));
        assert!(windows_auto_start_probe_value(Some(run), Some(&[])));
        // Not registered stays off whatever the approved record says.
        assert!(!windows_auto_start_probe_value(
            None,
            Some(approved_enabled)
        ));
        assert!(!windows_auto_start_probe_value(
            Some(&[0, 0]),
            Some(approved_enabled)
        ));

        // macOS: present plist, disabled only by override/plist key.
        assert!(!launch_agent_probe_value(false, Some(true)));
        assert!(launch_agent_probe_value(false, Some(false)));
        assert!(launch_agent_probe_value(false, None));
        assert!(!launch_agent_probe_value(true, None));
        assert!(!launch_agent_probe_value(true, Some(false)));

        // The disabled probe feeds the heal gate: a stale target
        // behind a disabled entry is left alone, the same stale
        // target behind an enabled entry heals at startup.
        let current = Path::new("/opt/new/openrecorder-launcher");
        let stale = Path::new("/opt/old/openrecorder-launcher");
        assert!(!autostart_heal_needed(
            windows_auto_start_probe_value(Some(run), Some(approved_disabled)),
            Some(stale),
            current,
            false
        ));
        assert!(autostart_heal_needed(
            launch_agent_probe_value(false, Some(false)),
            Some(stale),
            current,
            false
        ));
    }

    /// The startup existence probe is bounded: an unknown answer
    /// (target on a share too slow to answer) must never heal —
    /// timeout is not "missing", or a live-but-slow registration
    /// would be stolen. Only a definite `Some(false)` heals, and
    /// the probe is not called at all when the decision cannot
    /// heal regardless (disabled, no/relative target, or the
    /// target is the running exe itself). A broken entry (no
    /// usable program) heals without probing — there is no target
    /// to probe — but only while enabled.
    #[test]
    fn autostart_heal_unknown_probe_never_heals_and_skips_pointless_probes() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let stale = Path::new("/opt/old/openrecorder-launcher");
        assert!(autostart_heal_needed_probed(
            true,
            Some(stale),
            false,
            false,
            current,
            |_| Some(false)
        ));
        assert!(!autostart_heal_needed_probed(
            true,
            Some(stale),
            false,
            false,
            current,
            |_| Some(true)
        ));
        assert!(!autostart_heal_needed_probed(
            true,
            Some(stale),
            false,
            false,
            current,
            |_| None
        ));
        for (enabled, target) in [
            (false, Some(stale)),
            (true, None),
            (true, Some(current)),
            (true, Some(Path::new("openrecorder-launcher"))),
        ] {
            assert!(!autostart_heal_needed_probed(
                enabled,
                target,
                false,
                false,
                current,
                |_| panic!("probe must not run when heal is impossible")
            ));
        }
        // Broken entry: heals while enabled, never while disabled,
        // and the existence probe is pointless either way.
        assert!(autostart_heal_needed_probed(
            true,
            None,
            true,
            false,
            current,
            |_| panic!("probe must not run for a broken entry")
        ));
        assert!(!autostart_heal_needed_probed(
            false,
            None,
            true,
            false,
            current,
            |_| panic!("probe must not run for a disabled entry")
        ));
    }

    /// Stale-entry self-heal: only an enabled entry whose absolute
    /// target is gone heals (the broken-entry case is classified
    /// separately, below). Disabled/absent entries, a live other
    /// copy, the current exe itself, and relative targets must
    /// never be rewritten at startup.
    #[test]
    fn autostart_stale_entry_heal_decision_and_targets() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let stale = Path::new("/opt/old/openrecorder-launcher");
        assert!(autostart_heal_needed(true, Some(stale), current, false));
        // Turned off (or never on): never re-enable at startup.
        assert!(!autostart_heal_needed(false, Some(stale), current, false));
        // No target: the stale decision alone never heals (a
        // broken entry heals through `exec_broken`, not here).
        assert!(!autostart_heal_needed(true, None, current, false));
        // Target still exists (another copy, symlink): don't steal.
        assert!(!autostart_heal_needed(true, Some(stale), current, true));
        // Already pointing at this exe: no rewrite-every-launch.
        assert!(!autostart_heal_needed(true, Some(current), current, true));
        assert!(!autostart_heal_needed(true, Some(current), current, false));
        // Relative PATH-lookup entry: existence is not ours to judge.
        assert!(!autostart_heal_needed(
            true,
            Some(Path::new("openrecorder-launcher")),
            current,
            false
        ));

        // Windows Run values: quoted (args excluded), legacy
        // unquoted with spaces, unquoted with args, empty.
        assert_eq!(
            windows_run_target(r#""C:\Program Files\OMR\launcher.exe" nominimize"#),
            Some(PathBuf::from(r"C:\Program Files\OMR\launcher.exe"))
        );
        assert_eq!(
            windows_run_target(r"C:\Program Files\OMR\launcher.exe"),
            Some(PathBuf::from(r"C:\Program Files\OMR\launcher.exe"))
        );
        assert_eq!(
            windows_run_target(r"C:\OMR\launcher.exe nominimize"),
            Some(PathBuf::from(r"C:\OMR\launcher.exe"))
        );
        assert_eq!(windows_run_target(""), None);
        assert_eq!(windows_run_target(r#""""#), None);

        // macOS plist: first ProgramArguments string, XML-unescaped.
        assert_eq!(
            launch_agent_program_target(
                "<key>Label</key><string>x</string>\
                 <key>ProgramArguments</key><array>\
                 <string>/opt/A &amp; B/launcher</string></array>"
            ),
            Some(PathBuf::from("/opt/A & B/launcher"))
        );
        assert_eq!(launch_agent_program_target("<dict/>"), None);

        // Linux Exec values: quoted spaces, %% collapse, the
        // writer's double-escaped quote/$, args after the target,
        // duplicate Exec (last wins), other sections ignored.
        assert_eq!(
            autostart_exec_target(
                r#""/opt/My Apps/launcher""#,
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::Program(PathBuf::from("/opt/My Apps/launcher"))
        );
        assert_eq!(
            autostart_exec_target("/opt/100%%/launcher", &AutostartExecExpansion::default()),
            AutostartExecTarget::Program(PathBuf::from("/opt/100%/launcher"))
        );
        assert_eq!(
            autostart_exec_target(
                r#""/opt/a\\"b\\$c/launcher""#,
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::Program(PathBuf::from("/opt/a\"b$c/launcher"))
        );
        assert_eq!(
            autostart_exec_target(
                "/usr/bin/launcher nominimize",
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::Program(PathBuf::from("/usr/bin/launcher"))
        );
        assert_eq!(
            autostart_exec_target(r#""/unterminated"#, &AutostartExecExpansion::default()),
            AutostartExecTarget::NoProgram
        );
        assert_eq!(
            autostart_exec_target("", &AutostartExecExpansion::default()),
            AutostartExecTarget::NoProgram
        );
        // Spec-correct backslash: four in the file read back as
        // one; two in the file (keyfile layer only, as older or
        // simpler writers emit) still name the same path — inside
        // quotes a backslash before an ordinary character stays
        // literal, it does not eat the character.
        assert_eq!(
            autostart_exec_target(
                r#""/opt/a\\\\b/launcher""#,
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::Program(PathBuf::from(r"/opt/a\b/launcher"))
        );
        assert_eq!(
            autostart_exec_target(
                r#""/opt/a\\b/launcher""#,
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::Program(PathBuf::from(r"/opt/a\b/launcher"))
        );
        assert_eq!(
            autostart_exec_target(r"/opt/a\\b/launcher", &AutostartExecExpansion::default()),
            AutostartExecTarget::Program(PathBuf::from(r"/opt/a\b/launcher"))
        );
        // An invalid keyfile escape (`\"`, `\$`) makes the
        // desktop reject the entry: don't guess a target from it.
        assert_eq!(
            autostart_exec_target(
                r#""/opt/a\"b/launcher""#,
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::NoProgram
        );
        assert_eq!(
            autostart_exec_target(r"/opt/a\$b/launcher", &AutostartExecExpansion::default()),
            AutostartExecTarget::NoProgram
        );
        assert_eq!(
            autostart_exec_target(r"/opt/launcher\", &AutostartExecExpansion::default()),
            AutostartExecTarget::NoProgram
        );
        // Quoted and unquoted parts of one argument join, like
        // the desktop's own Exec parser.
        assert_eq!(
            autostart_exec_target(
                r#""/opt/My Apps/launcher"extra"#,
                &AutostartExecExpansion::default()
            ),
            AutostartExecTarget::Program(PathBuf::from("/opt/My Apps/launcherextra"))
        );
        let entry = "[Desktop Entry]\nExec=/old/launcher\nExec=/new/launcher\n\
                     [Desktop Action x]\nExec=/action/launcher\n";
        assert_eq!(
            autostart_entry_exec_value(entry).as_deref(),
            Some("/new/launcher")
        );
    }

    /// End-to-end on the Linux entry shape: a stale enabled entry
    /// probes on, parses to the missing target, and the heal
    /// rewrite repoints it at the current exe; the same stale
    /// entry GNOME-disabled probes off, so startup leaves it alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_stale_entry_heals_only_when_enabled() {
        let dir = temp_dir("autostart-heal");
        let stale = Path::new("/nonexistent-old-dir/openrecorder-launcher");
        let current = Path::new("/opt/new/openrecorder-launcher");
        apply_auto_start_linux_in(&dir, None, stale, true).unwrap();
        assert!(auto_start_probe_in(&dir));
        let text = fs::read_to_string(dir.join(AUTOSTART_DESKTOP_FILE)).unwrap();
        let target = autostart_entry_exec_value(&text).and_then(|value| {
            autostart_exec_target(&value, &AutostartExecExpansion::default()).program()
        });
        assert_eq!(target.as_deref(), Some(stale));
        assert!(autostart_heal_needed(
            auto_start_probe_in(&dir),
            target.as_deref(),
            current,
            stale.exists()
        ));
        // The heal rewrite itself (what startup applies).
        apply_auto_start_linux_in(&dir, None, current, true).unwrap();
        let text = fs::read_to_string(dir.join(AUTOSTART_DESKTOP_FILE)).unwrap();
        assert_eq!(
            autostart_entry_exec_value(&text)
                .and_then(|value| {
                    autostart_exec_target(&value, &AutostartExecExpansion::default()).program()
                })
                .as_deref(),
            Some(current)
        );
        assert!(auto_start_probe_in(&dir));

        // GNOME-disabled stale entry: probe off -> no heal, and the
        // disabled entry is left byte-for-byte alone.
        apply_auto_start_linux_in(&dir, None, stale, true).unwrap();
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        let disabled = fs::read_to_string(&path).unwrap().replace(
            "X-GNOME-Autostart-enabled=true",
            "X-GNOME-Autostart-enabled=false",
        );
        fs::write(&path, &disabled).unwrap();
        assert!(!autostart_heal_needed(
            auto_start_probe_in(&dir),
            Some(stale),
            current,
            false
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), disabled);
        let _ = fs::remove_dir_all(&dir);
    }

    /// An enabled entry naming no usable program probes on yet
    /// launches nothing at login; it must classify broken so the
    /// startup heal rewrites it. A user-disabled entry is never
    /// broken for heal purposes whatever its program line looks
    /// like, and a relative/PATH-lookup or live other-copy target
    /// is a working registration, not a broken one.
    #[test]
    fn autostart_broken_exec_entry_classification() {
        let current = Path::new("/opt/My Apps/openrecorder-launcher");
        let linux = |body: &str| {
            linux_autostart_registration(
                &format!("[Desktop Entry]\nType=Application\n{body}"),
                current,
                &["GNOME"],
            )
        };
        // Missing / empty / unparseable Exec, enabled: broken.
        for body in [
            "X-GNOME-Autostart-enabled=true\n",
            "Exec=\n",
            "Exec=   \n",
            "Exec=\"\"\n",
            "Exec=\"/unterminated\n",
            "Exec=/opt/a\\$b/launcher\n",
            // Exec parked in an action section autostarts nothing.
            "[Desktop Action x]\nExec=/usr/bin/launcher\n",
        ] {
            let reg = linux(body);
            assert!(reg.exec_broken, "{body:?}");
            assert_eq!(reg.target, None, "{body:?}");
        }
        // Duplicate Exec with different values: GLib runs the
        // last, systemd the first, so neither reading is safe
        // to heal over (see the conflicting-duplicate test).
        for body in ["Exec=/usr/bin/launcher\nExec=\n", "Exec=\nExec=/usr/bin/launcher\n"] {
            assert_eq!(linux(body), AutostartRegistration::default(), "{body:?}");
        }
        // User-disabled: respected, never healed over.
        for body in [
            "Hidden=true\n",
            "X-GNOME-Autostart-enabled=false\nExec=\"/unterminated\n",
            "Exec=\nHidden=true\n",
        ] {
            assert_eq!(linux(body), AutostartRegistration::default(), "{body:?}");
        }
        // Working registrations are not broken: absolute other
        // copy, relative PATH lookup, an `env` wrapper, and our
        // own written form.
        for (body, target) in [
            (
                "Exec=/opt/other/launcher\n",
                Path::new("/opt/other/launcher"),
            ),
            (
                "Exec=openrecorder-launcher\n",
                Path::new("openrecorder-launcher"),
            ),
            ("Exec=env FOO=1 /opt/launcher\n", Path::new("env")),
        ] {
            let reg = linux(body);
            assert!(!reg.exec_broken, "{body:?}");
            assert_eq!(reg.target.as_deref(), Some(target), "{body:?}");
        }
        let own = autostart_desktop_entry_text(current, None);
        let reg = linux_autostart_registration(&own, current, &["GNOME"]);
        assert!(!reg.exec_broken);
        assert_eq!(reg.target.as_deref(), Some(current));

        // Windows Run values: empty is unregistered, a present
        // value naming nothing is broken, anything naming a
        // program (quoted, legacy unquoted, %-expanded) is not.
        let win_current = Path::new(r"C:\OMR\launcher.exe");
        assert_eq!(
            windows_autostart_registration("", win_current),
            AutostartRegistration::default()
        );
        for value in ["\"\"", "   ", "\"C:\\unterminated"] {
            let reg = windows_autostart_registration(value, win_current);
            assert!(reg.exec_broken, "{value:?}");
            assert_eq!(reg.target, None, "{value:?}");
        }
        for value in [
            r#""C:\Program Files\OMR\launcher.exe""#,
            r"C:\OMR\launcher.exe nominimize",
            r"%ProgramFiles%\OMR\launcher.exe",
        ] {
            let reg = windows_autostart_registration(value, win_current);
            assert!(!reg.exec_broken, "{value:?}");
            assert!(reg.target.is_some(), "{value:?}");
        }

        // LaunchAgent plists: no program at all is broken; the
        // `Program` key launchd accepts instead of
        // `ProgramArguments` is a working registration.
        for text in [
            "<dict/>",
            "<key>ProgramArguments</key><array><string></string></array>",
            "<key>Program</key><string></string>",
            // An empty arguments array must not borrow a later
            // key's string as its program.
            "<key>ProgramArguments</key><array></array>             <key>WorkingDirectory</key><string>/tmp</string>",
        ] {
            let reg = macos_autostart_registration(text);
            assert!(reg.exec_broken, "{text:?}");
            assert_eq!(reg.target, None, "{text:?}");
        }
        for (text, target) in [
            (
                "<key>Program</key><string>/opt/launcher</string>",
                "/opt/launcher",
            ),
            (
                "<key>ProgramArguments</key><array><string></string></array>\
                 <key>Program</key><string>/opt/launcher</string>",
                "/opt/launcher",
            ),
        ] {
            let reg = macos_autostart_registration(text);
            assert!(!reg.exec_broken, "{text:?}");
            assert_eq!(reg.target.as_deref(), Some(Path::new(target)), "{text:?}");
        }
    }

    /// An enabled entry naming the running exe with a character
    /// that needs quoting left unquoted in the program token —
    /// written before the writer quoted `=`/`[]`/`{}`/control
    /// characters, or by hand — heals into the quoted form at
    /// startup instead of staying misreadable/expandable until
    /// Settings OK. The same shape naming another program, or
    /// behind a disabled/non-`Application`/desktop-excluded/
    /// unreadable entry, is left exactly as found.
    #[test]
    fn autostart_unquoted_exec_needing_quotes_heals() {
        let gnome: &[&str] = &["GNOME"];
        // Every character class the writer quotes, unquoted in an
        // entry naming the running exe: needs quoting, heals
        // without probing (the target is this exe), and never
        // heals behind a disabled probe.
        for c in "=[]{}\u{b}\u{c}\u{1b}\u{7f};&|<>~*?#()'$`".chars() {
            let current = PathBuf::from(format!("/opt/a{c}b/launcher"));
            let entry = format!("[Desktop Entry]\nType=Application\nExec=/opt/a{c}b/launcher\n");
            let reg = linux_autostart_registration(&entry, &current, gnome);
            assert_eq!(reg.target.as_deref(), Some(current.as_path()), "{c:?}");
            assert!(!reg.exec_broken, "{c:?}");
            assert!(reg.exec_needs_quoting, "{c:?}");
            assert!(
                autostart_heal_needed_probed(
                    true,
                    reg.target.as_deref(),
                    reg.exec_broken,
                    reg.exec_needs_quoting,
                    &current,
                    |_| panic!("current target must not be probed"),
                ),
                "{c:?}"
            );
            assert!(
                !autostart_heal_needed_probed(
                    false,
                    reg.target.as_deref(),
                    reg.exec_broken,
                    reg.exec_needs_quoting,
                    &current,
                    |_| panic!("disabled entry must not be probed"),
                ),
                "{c:?}"
            );
        }

        let current = Path::new("/opt/app[1]/launcher");
        let reg = |body: &str, desktops: &[&str]| {
            linux_autostart_registration(&format!("[Desktop Entry]\n{body}"), current, desktops)
        };
        // Partly quoted, `nominimize`, and a restriction that
        // includes this desktop: still heals, with the argument
        // and restriction carried for the rewrite to preserve.
        let r = reg("Type=Application\nExec=\"/opt/app\"[1]/launcher\n", gnome);
        assert!(r.exec_needs_quoting);
        let r = reg(
            "Type=Application\nOnlyShowIn=GNOME;KDE;\n\
             Exec=/opt/app[1]/launcher nominimize\n",
            gnome,
        );
        assert!(r.exec_needs_quoting);
        let restriction = r.desktop_restriction.as_ref().expect("restriction");
        assert_eq!(restriction.only_show_in.as_deref(), Some("GNOME;KDE;"));
        assert!(restriction.exec_nominimize);

        // Disabled, non-Application, desktop-excluded, and
        // structurally unreadable entries: never healed, however
        // unquoted the program token is.
        for body in [
            "Type=Application\nHidden=true\nExec=/opt/app[1]/launcher\n",
            "Type=Application\nHidden=1\nExec=/opt/app[1]/launcher\n",
            "Type=Application\nX-GNOME-Autostart-enabled=false\nExec=/opt/app[1]/launcher\n",
            "Type=Application\nX-GNOME-Autostart-enabled=0\nExec=/opt/app[1]/launcher\n",
            "Type=Link\nExec=/opt/app[1]/launcher\n",
            "Type=Application\nOnlyShowIn=KDE;\nExec=/opt/app[1]/launcher\n",
            "Type=Application\nNotShowIn=GNOME;\nExec=/opt/app[1]/launcher\n",
            "Type=Application\nExec=/opt/app[1]/launcher\ngarbage-line\n",
        ] {
            assert_eq!(
                reg(body, gnome),
                AutostartRegistration::default(),
                "{body:?}"
            );
        }
        assert_eq!(
            linux_autostart_registration(
                "Type=Application\nExec=/opt/app[1]/launcher\n",
                current,
                gnome,
            ),
            AutostartRegistration::default()
        );

        // Already canonical (quoted, with or without
        // `nominimize`), a plain unquoted path needing no
        // quotes, and `=`/field codes in arguments only: no
        // rewrite, so a healthy entry is not churned per launch.
        for body in [
            "Type=Application\nExec=\"/opt/app[1]/launcher\"\n",
            "Type=Application\nExec=\"/opt/app[1]/launcher\" nominimize\n",
        ] {
            let r = reg(body, gnome);
            assert!(!r.exec_needs_quoting, "{body:?}");
            assert_eq!(r.target.as_deref(), Some(current), "{body:?}");
        }
        let plain = Path::new("/opt/new/launcher");
        for body in [
            "Type=Application\nExec=/opt/new/launcher\n",
            "Type=Application\nExec=/opt/new/launcher --opt=1 %f\n",
            // Another copy, unquoted: a live registration the
            // heal must not steal to fix its quoting.
            "Type=Application\nExec=/opt/app[1]/launcher\n",
        ] {
            let r = linux_autostart_registration(&format!("[Desktop Entry]\n{body}"), plain, gnome);
            assert!(!r.exec_needs_quoting, "{body:?}");
            assert!(!r.exec_broken, "{body:?}");
        }

        // The heal rewrite itself: quoted `Exec` for the same
        // program, restriction/`nominimize`/custom name kept,
        // and the result no longer classifies as needing it.
        #[cfg(target_os = "linux")]
        {
            let dir = temp_dir("autostart-unquoted");
            let path = dir.join(AUTOSTART_DESKTOP_FILE);
            fs::write(
                &path,
                "[Desktop Entry]\nType=Application\nName=My Launcher\n\
                 OnlyShowIn=GNOME;KDE;\nExec=/opt/app[1]/launcher nominimize\n\
                 X-GNOME-Autostart-enabled=true\n",
            )
            .unwrap();
            assert!(auto_start_probe_in(&dir));
            let r =
                linux_autostart_registration(&fs::read_to_string(&path).unwrap(), current, gnome);
            assert!(r.exec_needs_quoting);
            apply_auto_start_linux_in_with_restriction(
                &dir,
                None,
                current,
                true,
                r.desktop_restriction.as_ref(),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            for preserved in [
                "Exec=\"/opt/app[1]/launcher\" nominimize\n",
                "OnlyShowIn=GNOME;KDE;\n",
                "Name=My Launcher\n",
            ] {
                assert!(text.contains(preserved), "{preserved:?} in {text}");
            }
            let healed = linux_autostart_registration(&text, current, gnome);
            assert!(!healed.exec_needs_quoting, "{text}");
            assert_eq!(healed.target.as_deref(), Some(current));
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Entry shapes that probe on yet launch nothing here, versus
    /// deliberate configurations the heal must not destroy:
    /// field-code-only `Exec` and a stale absolute `TryExec`
    /// guard are broken and heal; `Type=Link`/`Directory`, an
    /// `OnlyShowIn`/`NotShowIn` restriction excluding this
    /// desktop (or any restriction while the desktop is
    /// unknown), and user-disabled entries are respected exactly
    /// as configured, guard included.
    #[test]
    fn autostart_restricted_entry_and_try_exec_classification() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let reg = |body: &str, desktops: &[&str]| {
            linux_autostart_registration(&format!("[Desktop Entry]\n{body}"), current, desktops)
        };
        let gnome: &[&str] = &["GNOME"];

        // Field codes alone name no program at login: broken.
        for body in [
            "Type=Application\nExec=%f\n",
            "Type=Application\nExec=%u %i\n",
            "Type=Application\nExec=%d%v\n",
            "Type=Application\nExec=%k\n",
        ] {
            let r = reg(body, gnome);
            assert!(r.exec_broken, "{body:?}");
            assert_eq!(r.target, None, "{body:?}");
        }
        // A field code beside a real program, and the literal
        // `%%` program, are working registrations. So is a
        // quoted code: field codes must not be used inside a
        // quoted argument, so `"%c"`/`"%f"` name literal
        // programs, the quoted half of a mixed token survives,
        // and a code split across the quote boundary is literal
        // too — none of these is field-code-only, and the heal
        // must not rewrite them as broken.
        for (body, target) in [
            ("Type=Application\nExec=/opt/launcher %f\n", "/opt/launcher"),
            ("Type=Application\nExec=%f /opt/launcher\n", "%f"),
            ("Type=Application\nExec=%%\n", "%"),
            ("Type=Application\nExec=%%f\n", "%f"),
            ("Type=Application\nExec=\"%c\"\n", "%c"),
            ("Type=Application\nExec=\"%f\"\n", "%f"),
            ("Type=Application\nExec=\"%f\" %u\n", "%f"),
            ("Type=Application\nExec=%\"f\"\n", "%f"),
            (
                "Type=Application\nExec=\"/opt/%f/launcher\" %u\n",
                "/opt/%f/launcher",
            ),
            (
                "Type=Application\nExec=\"/opt/100%%/launcher\"\n",
                "/opt/100%/launcher",
            ),
        ] {
            let r = reg(body, gnome);
            assert!(!r.exec_broken, "{body:?}");
            assert_eq!(r.target.as_deref(), Some(Path::new(target)), "{body:?}");
        }

        // Non-Application Type: never broken, never healed, even
        // with no Exec or a stale TryExec. Duplicate Type with
        // different values never heals either (the parsers
        // disagree on which runs). Missing Type with a program
        // still registers.
        for body in [
            "Type=Link\nURL=https://example.invalid/\n",
            "Type=Directory\nExec=/nonexistent/launcher\n",
            "Type=\nExec=/nonexistent/launcher\n",
            "Type=application\nExec=/nonexistent/launcher\n",
            "Type=Application\nType=Link\n",
            "Type=Link\nTryExec=/nonexistent/guard\n",
            "Type=Link\nHidden=false\nExec=\n",
        ] {
            assert_eq!(
                reg(body, gnome),
                AutostartRegistration::default(),
                "{body:?}"
            );
        }
        assert_eq!(
            reg("Type=Link\nType=Application\nExec=/opt/launcher\n", gnome),
            AutostartRegistration::default()
        );
        let r = reg("Exec=/opt/launcher\n", gnome);
        assert!(!r.exec_broken);
        assert_eq!(r.target.as_deref(), Some(Path::new("/opt/launcher")));

        // Desktop restrictions: excluded here (or desktop
        // unknown) is respected even when Exec is missing/stale;
        // included here heals like any broken entry.
        for (body, desktops) in [
            ("Type=Application\nOnlyShowIn=KDE;\n", gnome),
            ("Type=Application\nOnlyShowIn=KDE;XFCE;\nExec=\n", gnome),
            ("Type=Application\nNotShowIn=GNOME;\nExec=\n", gnome),
            ("Type=Application\nOnlyShowIn=\nExec=\n", gnome),
            ("Type=Application\nOnlyShowIn=GNOME;\nExec=\n", &[][..]),
            ("Type=Application\nNotShowIn=KDE;\nExec=\n", &[][..]),
            (
                "Type=Application\nOnlyShowIn=KDE;\nTryExec=/nonexistent/guard\nExec=/opt/launcher\n",
                gnome,
            ),
        ] {
            assert_eq!(
                reg(body, desktops),
                AutostartRegistration::default(),
                "{body:?} {desktops:?}"
            );
        }
        for (body, desktops) in [
            ("Type=Application\nOnlyShowIn=GNOME;\nExec=\n", gnome),
            ("Type=Application\nOnlyShowIn=KDE;GNOME;\nExec=\n", gnome),
            ("Type=Application\nNotShowIn=KDE;\nExec=\n", gnome),
            ("Type=Application\nNotShowIn=\nExec=\n", gnome),
            (
                "Type=Application\nOnlyShowIn=GNOME;\nExec=\n",
                &["ubuntu", "GNOME"][..],
            ),
        ] {
            assert!(reg(body, desktops).exec_broken, "{body:?} {desktops:?}");
        }

        // An included-here restriction is carried for the heal
        // rewrite to preserve (raw spelling); an
        // empty NotShowIn restricts nothing; a restriction that
        // cannot be carried faithfully is never healed.
        let r = reg("Type=Application\nOnlyShowIn=GNOME; KDE;\nExec=\n", gnome);
        assert!(r.exec_broken);
        assert_eq!(
            r.desktop_restriction,
            Some(AutostartDesktopRestriction {
                only_show_in: Some("GNOME; KDE;".to_string()),
                not_show_in: None,
                extra_keys: Vec::new(),
                user_keys: Vec::new(),
                preamble_comment_lines: Vec::new(),
                comment_lines: Vec::new(),
                extra_groups: Vec::new(),
                exec_nominimize: false,
            })
        );
        // Duplicate OnlyShowIn with different values: the
        // parsers disagree on the scope, so it never heals.
        assert_eq!(
            reg(
                "Type=Application\nOnlyShowIn=KDE;\nOnlyShowIn=GNOME;\nNotShowIn=XFCE;\nExec=/opt/launcher\n",
                gnome,
            ),
            AutostartRegistration::default()
        );
        let r = reg(
            "Type=Application\nOnlyShowIn=GNOME;\nNotShowIn=XFCE;\nExec=/opt/launcher\n",
            gnome,
        );
        assert_eq!(
            r.desktop_restriction,
            Some(AutostartDesktopRestriction {
                only_show_in: Some("GNOME;".to_string()),
                not_show_in: Some("XFCE;".to_string()),
                extra_keys: Vec::new(),
                user_keys: Vec::new(),
                preamble_comment_lines: Vec::new(),
                comment_lines: Vec::new(),
                extra_groups: Vec::new(),
                exec_nominimize: false,
            })
        );
        let r = reg("Type=Application\nNotShowIn=\nExec=\n", gnome);
        assert!(r.exec_broken);
        assert_eq!(r.desktop_restriction, None);
        for body in [
            "Type=Application\nOnlyShowIn=GNOME;Bad<Name>;\nExec=\n",
            "Type=Application\nNotShowIn=KDE;\nOnlyShowIn=GNOME;\nExec=/opt/launcher\nTryExec=/nonexistent/guard\n",
        ] {
            // Second shape is preservable; only the first is not.
            let r = reg(body, gnome);
            if body.contains("Bad") {
                assert_eq!(r, AutostartRegistration::default(), "{body:?}");
            } else {
                assert!(r.desktop_restriction.is_some(), "{body:?}");
            }
        }
        let long = format!(
            "Type=Application\nOnlyShowIn=GNOME;{};\nExec=\n",
            "X".repeat(600)
        );
        assert_eq!(reg(&long, gnome), AutostartRegistration::default());

        // Desktop gating/scheduling keys are carried for the
        // heal rewrite too (last key wins, empty value gates
        // nothing); one that cannot be carried faithfully is
        // never healed, exactly like an implausible restriction.
        let r = reg(
            "Type=Application\nX-KDE-autostart-condition=ksmserver:General:loginMode:default\n\
             X-GNOME-Autostart-Delay=5\nX-GNOME-Autostart-Delay=10\n\
             X-GNOME-Autostart-Phase=Panel\nX-LXQt-Need-Tray=true\nExec=\n",
            gnome,
        );
        assert!(r.exec_broken);
        assert_eq!(
            r.desktop_restriction,
            Some(AutostartDesktopRestriction {
                only_show_in: None,
                not_show_in: None,
                extra_keys: vec![
                    (
                        "X-KDE-autostart-condition",
                        "ksmserver:General:loginMode:default".to_string()
                    ),
                    ("X-GNOME-Autostart-Phase", "Panel".to_string()),
                    ("X-GNOME-Autostart-Delay", "10".to_string()),
                    ("X-LXQt-Need-Tray", "true".to_string()),
                ],
                user_keys: Vec::new(),
                preamble_comment_lines: Vec::new(),
                comment_lines: Vec::new(),
                extra_groups: Vec::new(),
                exec_nominimize: false,
            })
        );
        let r = reg("Type=Application\nX-GNOME-Autostart-Delay=\nExec=\n", gnome);
        assert!(r.exec_broken);
        assert_eq!(r.desktop_restriction, None);
        for body in [
            "Type=Application\nX-GNOME-Autostart-Delay=5\\nHidden=true\nExec=\n",
            "Type=Application\nX-KDE-autostart-condition=<bad>\nExec=\n",
        ] {
            assert_eq!(
                reg(body, gnome),
                AutostartRegistration::default(),
                "{body:?}"
            );
        }

        // TryExec guard is carried through a healthy Exec (own
        // written form included); empty/invalid guards are
        // ignored by the desktop and classify as no guard (see
        // `linux_autostart_unparseable_try_exec_guard_is_ignored`);
        // spaces and keyfile escapes in the plain path string
        // survive.
        let own = autostart_desktop_entry_text(current, None);
        let r = linux_autostart_registration(
            &format!("{own}TryExec=/nonexistent-old/guard\n"),
            current,
            gnome,
        );
        assert!(!r.exec_broken);
        assert_eq!(r.target.as_deref(), Some(current));
        assert_eq!(
            r.try_exec.as_deref(),
            Some(Path::new("/nonexistent-old/guard"))
        );
        for body in [
            "Type=Application\nExec=/opt/launcher\nTryExec=\n",
            "Type=Application\nExec=/opt/launcher\nTryExec=/opt/a\\$b/guard\n",
        ] {
            let r = reg(body, gnome);
            assert!(!r.exec_broken, "{body:?}");
            assert_eq!(r.target.as_deref(), Some(Path::new("/opt/launcher")));
            assert_eq!(r.try_exec, None, "{body:?}");
        }
        let r = reg(
            "Type=Application\nExec=/opt/launcher\nTryExec=/opt/My Apps/guard\n",
            gnome,
        );
        assert_eq!(r.try_exec.as_deref(), Some(Path::new("/opt/My Apps/guard")));
        let r = reg(
            "Type=Application\nExec=/opt/launcher\nTryExec=/opt/a\\\\b/guard\n",
            gnome,
        );
        assert_eq!(r.try_exec.as_deref(), Some(Path::new(r"/opt/a\b/guard")));
        // User-disabled with a stale guard: untouched.
        assert_eq!(
            reg(
                "Type=Application\nHidden=true\nExec=/opt/launcher\nTryExec=/nonexistent/guard\n",
                gnome
            ),
            AutostartRegistration::default()
        );

        // TryExec heal decision: only a definite not-found guard
        // heals, absolute or relative; unknown and disabled never
        // do (disabled never probes).
        let guard = Path::new("/nonexistent-old/guard");
        assert!(autostart_try_exec_heal_needed(true, Some(guard), |_| Some(
            false
        )));
        assert!(!autostart_try_exec_heal_needed(
            true,
            Some(guard),
            |_| Some(true)
        ));
        assert!(!autostart_try_exec_heal_needed(true, Some(guard), |_| None));
        assert!(!autostart_try_exec_heal_needed(
            false,
            Some(guard),
            |_| panic!("probe must not run for a disabled entry")
        ));
        // A relative guard resolved nowhere heals like a stale
        // absolute one; resolved in PATH it does not.
        assert!(autostart_try_exec_heal_needed(
            true,
            Some(Path::new("guard")),
            |_| Some(false)
        ));
        assert!(!autostart_try_exec_heal_needed(
            true,
            Some(Path::new("guard")),
            |_| Some(true)
        ));
        assert!(!autostart_try_exec_heal_needed(true, None, |_| panic!(
            "probe must not run without a guard"
        )));

        // Launchable-target probe: executable file only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = temp_dir("autostart-exec-probe");
            let file = dir.join("launcher");
            fs::write(&file, b"x").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!autostart_target_executable(&file));
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(autostart_target_executable(&file));
            assert!(!autostart_target_executable(&dir));
            assert!(!autostart_target_executable(&dir.join("missing")));
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Mixed quoted/unquoted `Exec` tokens: the parts join into
    /// one argument, a code in the quoted part (or split across
    /// the boundary) stays literal, an unquoted file/URI or
    /// deprecated code embedded in the program token is removed
    /// as the desktop removes it at login (so the probe sees the
    /// program that launches, not a `%f` suffix that never
    /// exists), `%%` collapses in either part or split across
    /// it, and an empty quoted part joins without adding a
    /// program of its own.
    #[test]
    fn autostart_mixed_quoted_unquoted_exec_tokens() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let reg = |exec: &str| {
            linux_autostart_registration(
                &format!("[Desktop Entry]\nType=Application\nExec={exec}\n"),
                current,
                &["GNOME"],
            )
        };
        for (exec, target) in [
            // Quoted code inside a mixed token: literal text.
            (r#"--opt="%f""#, "--opt=%f"),
            (r#"/opt/launcher --opt="%f""#, "/opt/launcher"),
            (r#"pre"%f"post"#, "pre%fpost"),
            (r#""%f"post"#, "%fpost"),
            (r#"pre"%f""#, "pre%f"),
            // Unquoted code embedded in the program token:
            // removed at login, quoted program part survives.
            (r#""a b"%U"#, "a b"),
            (r#""/opt/a b"%f"#, "/opt/a b"),
            ("/opt/launcher%u", "/opt/launcher"),
            ("pre%fpost", "prepost"),
            ("--opt=%f", "--opt="),
            (r#""a b"%d"#, "a b"),
            (r#"%d"a b""#, "a b"),
            (r#""%f"%u"#, "%f"),
            (r#"%u"%f""#, "%f"),
            // Empty quoted part joins the neighbouring text.
            (r#"""/opt/launcher"#, "/opt/launcher"),
            (r#"/opt/""launcher"#, "/opt/launcher"),
            // `%%` collapses quoted, unquoted, or split.
            (r#"""%%"#, "%"),
            (r#"%%"""#, "%"),
            (r#""%%"%f"#, "%"),
            ("%%%f", "%"),
            (r#""%"%f"#, "%f"),
            (r#"%"%"f"#, "%f"),
            // A code-only token beside a real program is left
            // alone, empty quoted parts included.
            (r#"""%f /opt/launcher"#, "%f"),
            (r#"%f"" /opt/launcher"#, "%f"),
            (r#"""%f%u /opt/launcher"#, "%f%u"),
            // Escaped quote inside the quoted part, then an
            // unquoted code; a backslash before `%` in quotes
            // stays literal with it.
            (r#""/opt/a\\"b"%f"#, "/opt/a\"b"),
            (r#""\\%f""#, "\\%f"),
        ] {
            let r = reg(exec);
            assert!(!r.exec_broken, "{exec:?}");
            assert_eq!(r.target.as_deref(), Some(Path::new(target)), "{exec:?}");
        }
        // Nothing but codes (empty quoted parts add no program),
        // or an empty first token: broken, heal rewrites it.
        for exec in [
            r#"""%f"#,
            r#"%f"""#,
            r#"""%f%u"#,
            r#"""%f ""%i"#,
            r#""" /opt/launcher"#,
        ] {
            let r = reg(exec);
            assert!(r.exec_broken, "{exec:?}");
            assert_eq!(r.target, None, "{exec:?}");
        }
    }

    /// `%c`/`%k` embedded in the program token expand as the
    /// desktop expands them at login (entry name / desktop file
    /// location), so the probe sees the program that actually
    /// launches instead of a literal `%c`/`%k` path that never
    /// exists and would heal a working entry away. When the
    /// expansion cannot be known faithfully — no/empty/invalid
    /// selected `Name`, no known entry location, or an embedded
    /// `%i` (two arguments, only meaningful standing alone) —
    /// the entry declines: not broken, no target, never healed
    /// over. Quoted or split codes and `%%` stay literal, as
    /// pinned for the other codes.
    #[test]
    fn autostart_exec_name_location_icon_codes() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let location = Path::new("/home/u/.config/autostart/launcher.desktop");
        let no_locale = autostart_locale_candidates(None, None, None, None);
        let reg = |body: &str| {
            linux_autostart_registration_at(
                &format!("[Desktop Entry]\nType=Application\n{body}"),
                current,
                &["GNOME"],
                Some(location),
                no_locale.as_ref(),
            )
        };
        // Embedded %c expands from Name (last Name wins, keyfile
        // escapes undone, spaces stay inside the one argument).
        for (body, target) in [
            ("Name=MyLauncher\nExec=/opt/%c/run\n", "/opt/MyLauncher/run"),
            ("Name=Old\nName=New\nExec=/opt/%c/run\n", "/opt/New/run"),
            (
                "Name=My\\sLauncher\nExec=/opt/%c/run\n",
                "/opt/My Launcher/run",
            ),
            ("Name=launcher\nExec=%c-helper\n", "launcher-helper"),
            // No session locale: a localised Name the locale does
            // not select does not shadow the unlocalised one.
            (
                "Name=MyLauncher\nName[vi]=TrinhChay\nExec=/opt/%c/run\n",
                "/opt/MyLauncher/run",
            ),
            // Embedded %k expands from the entry file location.
            (
                "Exec=%k-helper\n",
                "/home/u/.config/autostart/launcher.desktop-helper",
            ),
            (
                "Exec=/opt/%k/run\n",
                "/opt//home/u/.config/autostart/launcher.desktop/run",
            ),
            // Quoted/split codes and %% stay literal.
            ("Name=MyLauncher\nExec=\"/opt/%c/run\"\n", "/opt/%c/run"),
            ("Name=MyLauncher\nExec=/opt/%\"c\"/run\n", "/opt/%c/run"),
            ("Name=MyLauncher\nExec=/opt/%%c/run\n", "/opt/%c/run"),
            ("Exec=\"/opt/%k/run\"\n", "/opt/%k/run"),
            ("Exec=\"/opt/%i/run\"\n", "/opt/%i/run"),
            // A lone code beside a real program keeps its literal
            // text, as with %f.
            ("Name=MyLauncher\nExec=%c /opt/launcher\n", "%c"),
            ("Exec=%i /opt/launcher\n", "%i"),
        ] {
            let r = reg(body);
            assert!(!r.exec_broken, "{body:?}");
            assert_eq!(r.target.as_deref(), Some(Path::new(target)), "{body:?}");
        }
        // The expanded target is what the heal decision probes:
        // a live expanded program is never stolen, a gone one
        // heals like any stale absolute target.
        let r = reg("Name=MyLauncher\nExec=/opt/%c/run\n");
        assert!(!autostart_heal_needed(
            true,
            r.target.as_deref(),
            current,
            true
        ));
        assert!(autostart_heal_needed(
            true,
            r.target.as_deref(),
            current,
            false
        ));
        // Undecidable expansions decline: not broken, no target,
        // and the heal decision never probes or rewrites them.
        for body in [
            // %c without a usable selected Name.
            "Exec=/opt/%c/run\n",
            "Name=\nExec=/opt/%c/run\n",
            "Name=Bad\\qName\nExec=/opt/%c/run\n",
            // Only a localised Name, and no locale selects it.
            "Name[vi]=TrinhChay\nExec=/opt/%c/run\n",
            // Embedded %i, Icon present or not.
            "Exec=/opt/%i/run\n",
            "Icon=/opt/icon.png\nExec=/opt/%i/run\n",
            "Exec=pre%i\n",
        ] {
            let r = reg(body);
            assert!(!r.exec_broken, "{body:?}");
            assert_eq!(r.target, None, "{body:?}");
            assert!(
                !autostart_heal_needed_probed(
                    true,
                    r.target.as_deref(),
                    r.exec_broken,
                    r.exec_needs_quoting,
                    current,
                    |_| panic!("probe must not run for an undecidable entry")
                ),
                "{body:?}"
            );
        }
        // %k without a known entry location declines the same way.
        let r = linux_autostart_registration(
            "[Desktop Entry]\nType=Application\nExec=/opt/%k/run\n",
            current,
            &["GNOME"],
        );
        assert!(!r.exec_broken);
        assert_eq!(r.target, None);
        // Codes alone still name no program, name/location known
        // or not: broken, heal rewrites it.
        for body in ["Name=MyLauncher\nExec=%c\n", "Exec=%k\n", "Exec=%i\n"] {
            let r = reg(body);
            assert!(r.exec_broken, "{body:?}");
            assert_eq!(r.target, None, "{body:?}");
        }
        // End to end: the entry file's own path is the %k value.
        #[cfg(target_os = "linux")]
        {
            let dir = temp_dir("autostart-exec-k");
            let path = dir.join(AUTOSTART_DESKTOP_FILE);
            fs::write(&path, "[Desktop Entry]\nType=Application\nExec=%k-helper\n").unwrap();
            let r = linux_autostart_registration_in(&dir, current);
            assert!(!r.exec_broken);
            assert_eq!(
                r.target.as_deref(),
                Some(Path::new(&format!("{}-helper", path.display())))
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// `%c` is the translated name: a localised `Name[LOCALE]`
    /// the session locale selects expands embedded in the
    /// program token — preferred over the unlocalised `Name`,
    /// and on its own when the entry carries no unlocalised
    /// `Name` at all — instead of declining. Selection follows
    /// `LANGUAGE` (a colon-separated priority list, each entry
    /// with its full fallback chain, winning outright over the
    /// `LC_*`/`LANG` language), else the first non-empty of
    /// `LC_ALL`, `LC_MESSAGES`, `LANG`. Three fallback chains
    /// are modelled — the desktop-entry specification's
    /// (`lang_COUNTRY@MODIFIER`, `lang_COUNTRY`,
    /// `lang@MODIFIER`, `lang`, extended to script locales as
    /// full form, script, country, language), GLib's
    /// language list (modifier before country, a script
    /// locale's full form straight to the language, always
    /// ending in `C`) and KDE's single normalised locale
    /// (exact `lang_COUNTRY`, else the bare language; only
    /// the first `LANGUAGE` entry can take over from the
    /// `LC_*`/`LANG` base, and a `C`/`POSIX` base ignores
    /// `LANGUAGE` entirely) — and `%c` expands only when
    /// every chain selects the same value. The locale
    /// values are injected,
    /// never read from the real environment. No matching
    /// localisation and no unlocalised `Name`, a selected
    /// name that is empty/unparseable, a malformed `Name[…]`
    /// key, a chain disagreement, or a deciding locale value
    /// that cannot be matched faithfully still declines: not
    /// broken, no target, never healed over.
    #[test]
    fn autostart_exec_localised_name_codes() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let reg = |body: &str,
                   language: Option<&str>,
                   lc_all: Option<&str>,
                   lc_messages: Option<&str>,
                   lang: Option<&str>| {
            let candidates = autostart_locale_candidates(language, lc_all, lc_messages, lang);
            linux_autostart_registration_at(
                &format!("[Desktop Entry]\nType=Application\n{body}"),
                current,
                &["GNOME"],
                None,
                candidates.as_ref(),
            )
        };
        // Candidate order for one locale under each chain,
        // encoding stripped: the specification tries the
        // country before the modifier, GLib the modifier
        // before the country and always ends in `C`; a script
        // locale's GLib chain skips the script and country
        // intermediates the spec extension tries. KDE tries
        // only its normalised `lang_COUNTRY` (the script form
        // is a maybe) and the bare language.
        let chains = |spec: &[&str], glib: &[&str], kde: &[&str], kde_maybe: &[&str]| {
            Some(AutostartLocaleCandidates {
                spec: spec.iter().map(|c| c.to_string()).collect(),
                glib: glib.iter().map(|c| c.to_string()).collect(),
                kde: kde.iter().map(|c| c.to_string()).collect(),
                kde_maybe: kde_maybe.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            })
        };
        assert_eq!(
            autostart_locale_candidates(None, None, None, Some("sr_RS.UTF-8@latin")),
            chains(
                &["sr_RS@latin", "sr_RS", "sr@latin", "sr"],
                &["sr_RS@latin", "sr@latin", "sr_RS", "sr", "C"],
                &["sr_RS", "sr"],
                &["sr_Latn_RS"],
            )
        );
        assert_eq!(
            autostart_locale_candidates(None, None, None, Some("zh_Hans_CN.UTF-8")),
            chains(
                &["zh_Hans_CN", "zh_Hans", "zh_CN", "zh"],
                &["zh_Hans_CN", "zh", "C"],
                &["zh_CN", "zh"],
                &["zh_Hans_CN"],
            )
        );
        assert_eq!(
            autostart_locale_candidates(None, None, None, Some("zh_Hans_CN@foo")),
            chains(
                &[
                    "zh_Hans_CN@foo",
                    "zh_Hans_CN",
                    "zh_Hans",
                    "zh_CN",
                    "zh@foo",
                    "zh"
                ],
                &["zh_Hans_CN@foo", "zh@foo", "zh_Hans_CN", "zh", "C"],
                &["zh_CN", "zh"],
                &["zh_Hans_CN"],
            )
        );
        assert_eq!(
            autostart_locale_candidates(None, None, None, None),
            chains(&[], &["C"], &["C"], &[])
        );
        // (body, LANGUAGE, LC_ALL, LC_MESSAGES, LANG, target)
        for (body, language, lc_all, lc_messages, lang, target) in [
            // Localised only, selected by the locale.
            (
                "Name[vi]=TrinhChay\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN.UTF-8"),
                "/opt/TrinhChay/run",
            ),
            // A matching localisation beats the unlocalised Name;
            // keyfile escapes in it are undone, last duplicate wins.
            (
                "Name=MyLauncher\nName[vi]=Old\nName[vi]=Trinh\\sChay\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
                "/opt/Trinh Chay/run",
            ),
            // The country form is where every chain lands when
            // no modifier key competes; a modifier key KDE
            // never selects declines below.
            (
                "Name=Plain\nName[sr]=Lang\nName[sr_RS]=Country\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS@latin"),
                "/opt/Country/run",
            ),
            (
                "Name=Plain\nName[sr_RS]=Same\nName[sr@latin]=Same\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS@latin"),
                "/opt/Same/run",
            ),
            (
                "Name=Plain\nName[sr]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS@latin"),
                "/opt/Lang/run",
            ),
            // A locale without a modifier/country never matches a
            // key carrying one; the unlocalised Name is used.
            (
                "Name=Plain\nName[sr@latin]=Modifier\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS"),
                "/opt/Plain/run",
            ),
            (
                "Name=Plain\nName[sr_RS]=Country\nName[sr]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr@latin"),
                "/opt/Lang/run",
            ),
            // An encoding-bearing key carrying the value every
            // chain already selects, and one no chain tries,
            // change nothing (differing ones decline below).
            (
                "Name[vi]=Same\nName[vi.UTF-8]=Same\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN.UTF-8"),
                "/opt/Same/run",
            ),
            (
                "Name=Plain\nName[fr.UTF-8]=FrEnc\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN.UTF-8"),
                "/opt/Plain/run",
            ),
            // LANGUAGE: each list entry's whole chain is tried
            // before the next entry, and it wins over LANG.
            (
                "Name=Plain\nName[vi]=Vi\nName[fr]=Fr\nExec=/opt/%c/run\n",
                Some("fr_CA:vi_VN"),
                None,
                None,
                Some("vi_VN"),
                "/opt/Fr/run",
            ),
            // LANGUAGE matching nothing falls back to the
            // unlocalised Name, not to the LANG language.
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("fr"),
                None,
                None,
                Some("vi_VN"),
                "/opt/Plain/run",
            ),
            // An empty LANGUAGE list does not decide anything.
            (
                "Name[vi]=Vi\nExec=/opt/%c/run\n",
                Some("::"),
                Some("vi_VN"),
                None,
                None,
                "/opt/Vi/run",
            ),
            // LC_ALL beats LC_MESSAGES beats LANG; empty values
            // count as unset.
            (
                "Name=Plain\nName[fr]=Fr\nName[vi]=Vi\nName[de]=De\nExec=/opt/%c/run\n",
                None,
                Some("fr_FR"),
                Some("vi_VN"),
                Some("de_DE"),
                "/opt/Fr/run",
            ),
            (
                "Name=Plain\nName[fr]=Fr\nName[vi]=Vi\nName[de]=De\nExec=/opt/%c/run\n",
                None,
                Some(""),
                Some("vi_VN"),
                Some("de_DE"),
                "/opt/Vi/run",
            ),
            (
                "Name=Plain\nName[fr]=Fr\nName[vi]=Vi\nName[de]=De\nExec=/opt/%c/run\n",
                None,
                None,
                Some(""),
                Some("de_DE"),
                "/opt/De/run",
            ),
            // Script locales: the bare language is where every
            // chain agrees, so that expands instead of
            // declining outright; the full script form KDE
            // normalises away declines below.
            (
                "Name=Plain\nName[zh]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN"),
                "/opt/Lang/run",
            ),
            (
                "Name=Plain\nName[sr]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_Latn_RS"),
                "/opt/Lang/run",
            ),
            // A script key the session does not select does not
            // block the unlocalised Name.
            (
                "Name=Plain\nName[zh_Hans_CN]=Full\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("fr_FR"),
                "/opt/Plain/run",
            ),
            // LANGUAGE entries with script locales chain per
            // entry before the next list entry; KDE's single
            // locale is the first entry's language here.
            (
                "Name=Plain\nName[zh]=Zh\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("zh_Hans_CN:vi_VN"),
                None,
                None,
                Some("zh_CN"),
                "/opt/Zh/run",
            ),
            // Name[C] does not shadow a localisation every
            // chain selects first (outside an en_US KDE
            // locale, which keeps it — see below).
            (
                "Name=Plain\nName[C]=CName\nName[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN"),
                "/opt/Vi/run",
            ),
            // KDE agreeing: the first LANGUAGE entry is its
            // locale, a bare LANGUAGE language beside the same
            // country LANG selects the country value every
            // chain lands on, and an en_US Name[C] carrying
            // the selected value changes nothing.
            (
                "Name=Plain\nName[vi]=Vi\nName[fr]=Fr\nExec=/opt/%c/run\n",
                Some("vi:fr"),
                None,
                None,
                Some("vi_VN"),
                "/opt/Vi/run",
            ),
            (
                "Name=Plain\nName[fr_FR]=Same\nName[fr]=Same\nExec=/opt/%c/run\n",
                Some("fr"),
                None,
                None,
                Some("fr_FR.UTF-8"),
                "/opt/Same/run",
            ),
            (
                "Name=Plain\nName[en_US]=Country\nName[en]=Lang\n\
                 Name[C]=Country\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("en_US.UTF-8"),
                "/opt/Country/run",
            ),
            // The C locale selects Name[C], else the unlocalised.
            (
                "Name=Plain\nName[C]=CName\nName[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                Some("C"),
                None,
                Some("vi_VN"),
                "/opt/CName/run",
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                Some("C.UTF-8"),
                None,
                Some("vi_VN"),
                "/opt/Plain/run",
            ),
            // A Name parked in a [Desktop Action] section is not
            // the entry's name.
            (
                "Name[vi]=Vi\nExec=/opt/%c/run\n[Desktop Action x]\n\
                 Name[vi]=Action\nName=ActionPlain\n",
                None,
                None,
                None,
                Some("vi"),
                "/opt/Vi/run",
            ),
            // An undecidable locale value does not block the
            // unlocalised Name when no localisation exists.
            (
                "Name=Plain\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("not a locale"),
                "/opt/Plain/run",
            ),
        ] {
            let r = reg(body, language, lc_all, lc_messages, lang);
            assert!(!r.exec_broken, "{body:?}");
            assert_eq!(r.target.as_deref(), Some(Path::new(target)), "{body:?}");
        }
        // The localised expanded target is what the heal
        // decision probes, like any other expanded program.
        let r = reg(
            "Name[vi]=TrinhChay\nExec=/opt/%c/run\n",
            None,
            None,
            None,
            Some("vi_VN.UTF-8"),
        );
        assert!(!autostart_heal_needed(
            true,
            r.target.as_deref(),
            current,
            true
        ));
        assert!(autostart_heal_needed(
            true,
            r.target.as_deref(),
            current,
            false
        ));
        // Undecidable selections decline: not broken, no target,
        // and the heal decision never probes or rewrites them.
        for (body, language, lc_all, lc_messages, lang) in [
            // Localised only and no locale selects it.
            (
                "Name[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("fr_FR"),
            ),
            ("Name[vi]=Vi\nExec=/opt/%c/run\n", None, None, None, None),
            // LANGUAGE matching nothing does not fall through to
            // the LANG language for a localised-only entry.
            (
                "Name[vi]=Vi\nExec=/opt/%c/run\n",
                Some("fr"),
                None,
                None,
                Some("vi_VN"),
            ),
            // The selected localisation is empty/unparseable: no
            // fallback to the unlocalised Name the desktop would
            // not have used either.
            (
                "Name=Plain\nName[vi]=\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
            ),
            (
                "Name=Plain\nName[vi]=Bad\\qName\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
            ),
            // A malformed Name[…] key might be the one the
            // desktop picks, so it declines even beside a match.
            (
                "Name=Plain\nName[vi]=Vi\nName[fr=Fr\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
            ),
            (
                "Name=Plain\nName[]=Empty\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
            ),
            (
                "Name=Plain\nName[_VN]=NoLang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN"),
            ),
            // A deciding locale value that is not a locale name
            // cannot be matched faithfully while localised keys
            // are present.
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi VN"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("vi:bad locale"),
                None,
                None,
                None,
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                Some("vi_VN.UTF-8@latin@x"),
                None,
                Some("vi_VN"),
            ),
            // Chain disagreements: the specification and GLib
            // select different values, so which name the
            // launching desktop expands is undecidable here.
            // Country vs modifier, both present:
            (
                "Name=Plain\nName[sr]=Lang\nName[sr@latin]=Modifier\n\
                 Name[sr_RS]=Country\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS@latin"),
            ),
            // Script intermediate vs bare language / plain:
            (
                "Name=Plain\nName[zh]=Lang\nName[zh_Hans]=Script\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN"),
            ),
            (
                "Name=Plain\nName[zh_Hans]=Script\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN"),
            ),
            // Country intermediate vs bare language / plain:
            (
                "Name=Plain\nName[zh]=Lang\nName[zh_CN]=Country\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN"),
            ),
            (
                "Name=Plain\nName[zh_TW]=Country\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hant_TW"),
            ),
            (
                "Name=Plain\nName[sr_Latn]=Script\nName[sr_RS]=Country\n\
                 Exec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_Latn_RS"),
            ),
            // Name[C] vs the unlocalised Name under a non-C
            // locale, and with no locale at all: GLib's chain
            // ends in C, the specification's in the plain Name.
            (
                "Name=Plain\nName[C]=CName\nName[fr]=Fr\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN"),
            ),
            (
                "Name=Plain\nName[C]=CName\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                None,
            ),
            // Encoding-bearing keys: GLib selects
            // Name[vi.UTF-8] only under an exactly matching
            // session encoding and the specification's key
            // form has no encoding, so a differing value on a
            // key any chain tries in stripped form is
            // undecidable — beside the bare key, on its own
            // beside the plain Name (matching, non-matching
            // and absent session encoding alike), and on a
            // script intermediate.
            (
                "Name[vi]=Old\nName[vi.UTF-8]=New\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN"),
            ),
            (
                "Name=Plain\nName[vi.UTF-8]=Enc\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN.UTF-8"),
            ),
            (
                "Name=Plain\nName[vi.UTF-8]=Enc\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN"),
            ),
            (
                "Name=Plain\nName[vi.UTF-8]=Enc\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_VN.utf8"),
            ),
            (
                "Name=Plain\nName[zh_Hans.UTF-8]=ScriptEnc\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN.UTF-8"),
            ),
            // More than two locale fields is outside the form
            // this reader matches, in a key or in the session.
            (
                "Name=Plain\nName[vi]=Vi\nName[a_b_c_d]=Deep\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("a_b_c_d"),
            ),
            // KDE never selects a @modifier, script-only or
            // script-country key, and never a later LANGUAGE
            // entry with no base locale to refine: the spec
            // and GLib chains agree on these, KDE lands on the
            // country, language or plain value instead.
            (
                "Name=Plain\nName[sr]=Lang\nName[sr@latin]=Modifier\n\
                 Name[sr_RS]=Country\nName[sr_RS@latin]=Full\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS.UTF-8@latin"),
            ),
            (
                "Name=Plain\nName[sr]=Lang\nName[sr@latin]=Modifier\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("sr_RS@latin"),
            ),
            (
                "Name[vi]=Vi\nExec=/opt/%c/run\n",
                Some("fr_CA:vi"),
                None,
                None,
                None,
            ),
            (
                "Name=Plain\nName[zh]=Lang\nName[zh_CN]=Country\n\
                 Name[zh_Hans]=Script\nName[zh_Hans_CN]=Full\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN.UTF-8"),
            ),
            (
                "Name=Plain\nName[zh_Hant_TW]=Full\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hant_TW"),
            ),
            (
                "Name=Plain\nName[zh_Hans]=Script\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans"),
            ),
            (
                "Name=Plain\nName[zh@foo]=Modifier\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("zh_Hans_CN@foo"),
            ),
            // KDE selects from a single locale, not the whole
            // LANGUAGE list: a later list entry, a C/POSIX base
            // or first entry, an empty first entry, and a bare
            // LANGUAGE language beside a country LANG all select
            // a different name there than the chains above.
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("fr:vi"),
                None,
                None,
                Some("fr_FR"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("vi"),
                None,
                None,
                Some("C"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("vi"),
                Some("POSIX"),
                None,
                Some("vi_VN"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("C:vi"),
                None,
                None,
                Some("fr_FR"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some(":vi"),
                None,
                None,
                Some("fr_FR"),
            ),
            (
                "Name=Plain\nName[fr_FR]=Country\nName[fr]=Lang\nExec=/opt/%c/run\n",
                Some("fr"),
                None,
                None,
                Some("fr_FR.UTF-8"),
            ),
            // KDE's single locale is normalised (country case)
            // and its en_US form also keeps a Name[C] key, so
            // both can shadow what the other chains select.
            (
                "Name=Plain\nName[vi_VN]=Country\nName[vi]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi_vn.UTF-8"),
            ),
            (
                "Name=Plain\nName[en]=Lang\nName[C]=CName\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("en_US.UTF-8"),
            ),
            // A bare language's default country is KDE's
            // choice, a C.UTF-8 base may or may not let
            // LANGUAGE take over there, and a three-letter
            // language may canonicalise to another form.
            (
                "Name=Plain\nName[vi_VN]=Country\nName[vi]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("vi"),
            ),
            (
                "Name=Plain\nName[vi]=Vi\nExec=/opt/%c/run\n",
                Some("vi"),
                Some("C.UTF-8"),
                None,
                Some("vi_VN"),
            ),
            (
                "Name=Plain\nName[fil]=Lang\nExec=/opt/%c/run\n",
                None,
                None,
                None,
                Some("fil_PH"),
            ),
        ] {
            let r = reg(body, language, lc_all, lc_messages, lang);
            assert!(!r.exec_broken, "{body:?}");
            assert_eq!(r.target, None, "{body:?}");
            assert!(
                !autostart_heal_needed_probed(
                    true,
                    r.target.as_deref(),
                    r.exec_broken,
                    r.exec_needs_quoting,
                    current,
                    |_| panic!("probe must not run for an undecidable entry")
                ),
                "{body:?}"
            );
        }
    }

    /// End-to-end on the Linux entry shape: an enabled entry with
    /// a missing/invalid `Exec` probes on, classifies broken, and
    /// the heal rewrite repoints it at the current exe; the same
    /// entry user-disabled probes off and is left byte-for-byte
    /// alone, and an unreadable/non-UTF-8 entry is never rewritten
    /// blind (it may be a disabled entry we cannot parse).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_broken_exec_entry_heals_only_when_enabled() {
        let dir = temp_dir("autostart-broken");
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        for broken in [
            "[Desktop Entry]\nType=Application\nX-GNOME-Autostart-enabled=true\n",
            "[Desktop Entry]\nType=Application\nExec=\n",
            "[Desktop Entry]\nType=Application\nExec=\"/unterminated\n",
        ] {
            fs::write(&path, broken).unwrap();
            assert!(auto_start_probe_in(&dir), "{broken:?}");
            let reg = linux_autostart_registration_in(&dir, current);
            assert!(reg.exec_broken, "{broken:?}");
            assert!(autostart_heal_needed_probed(
                auto_start_probe_in(&dir),
                reg.target.as_deref(),
                reg.exec_broken,
                reg.exec_needs_quoting,
                current,
                |_| panic!("probe must not run for a broken entry")
            ));
            // The heal rewrite itself (what startup applies).
            apply_auto_start_linux_in(&dir, None, current, true).unwrap();
            let reg = linux_autostart_registration_in(&dir, current);
            assert!(!reg.exec_broken);
            assert_eq!(reg.target.as_deref(), Some(current));
            assert!(auto_start_probe_in(&dir));
        }

        // User-disabled broken entry: probe off, no heal, untouched.
        let disabled = "[Desktop Entry]\nType=Application\nHidden=true\n";
        fs::write(&path, disabled).unwrap();
        assert!(!auto_start_probe_in(&dir));
        let reg = linux_autostart_registration_in(&dir, current);
        assert!(!autostart_heal_needed_probed(
            auto_start_probe_in(&dir),
            reg.target.as_deref(),
            reg.exec_broken,
            reg.exec_needs_quoting,
            current,
            |_| panic!("probe must not run for a disabled entry")
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), disabled);

        // Unreadable-but-present (a directory where the file
        // belongs) and non-UTF-8 entries probe on — OK must not
        // delete them — but never classify broken.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(auto_start_probe_in(&dir));
        assert_eq!(
            linux_autostart_registration_in(&dir, current),
            AutostartRegistration::default()
        );
        fs::remove_dir(&path).unwrap();
        fs::write(&path, b"[Desktop Entry]\nExec=/opt/\xff/launcher\n").unwrap();
        assert!(auto_start_probe_in(&dir));
        assert_eq!(
            linux_autostart_registration_in(&dir, current),
            AutostartRegistration::default()
        );

        // Missing entry: probe off, nothing to heal.
        fs::remove_file(&path).unwrap();
        assert!(!auto_start_probe_in(&dir));
        assert_eq!(
            linux_autostart_registration_in(&dir, current),
            AutostartRegistration::default()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The autostart entry is read synchronously at launcher
    /// startup (stale-entry heal) and when Settings opens. A
    /// huge/corrupt entry must not be loaded whole, and a FIFO
    /// squatting on the entry path must not block startup waiting
    /// for a writer: both read as unreadable-but-present (probe
    /// on, so OK never deletes them blind; registration default,
    /// so the heal leaves them exactly as found), like a
    /// directory or a non-UTF-8 entry already does. A truncated
    /// prefix must never parse instead: duplicate keys are
    /// last-wins, so a `Hidden=true` past the cap would flip the
    /// verdict if only the head were read.
    #[cfg(target_os = "linux")]
    #[test]
    fn autostart_entry_read_bounded_oversized_and_fifo() {
        let dir = temp_dir("autostart-bounded");
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        let mut text = String::from("[Desktop Entry]\nType=Application\nExec=/opt/old/launcher\n");
        text.push_str(&"#".repeat(300 * 1024));
        text.push_str("\nHidden=true\n");
        fs::write(&path, &text).unwrap();
        assert!(
            auto_start_probe_in(&dir),
            "oversized entry probes unreadable-but-present, not disabled"
        );
        assert_eq!(
            linux_autostart_registration_in(&dir, current),
            AutostartRegistration::default(),
            "oversized entry is never classified/healed from a prefix"
        );
        // A FIFO at the entry path reads the same way at once,
        // instead of blocking on open.
        fs::remove_file(&path).unwrap();
        if std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(auto_start_probe_in(&dir), "FIFO entry probes present");
            assert_eq!(
                linux_autostart_registration_in(&dir, current),
                AutostartRegistration::default()
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// w10-settings-lenient-siblings-ftx: a wrong-typed field drops only
    /// that field (`serde(default)` fills it) instead of resetting the
    /// whole document — same per-field isolation as
    /// `settings_store::parse_settings_lenient`.
    #[test]
    fn launcher_settings_lenient_per_field() {
        let dir = temp_dir("lenient");
        let path = dir.join("launcher_settings.json");
        // AutoStart wrong-typed -> default(false); a hypothetical sibling
        // field would still load (only one field exists today).
        fs::write(&path, r#"{"AutoStart":"yes-please"}"#).unwrap();
        assert_eq!(
            load_launcher_settings_from(&path),
            LauncherSettingsStore::default()
        );
        // Non-object top level -> default.
        fs::write(&path, r#"["AutoStart"]"#).unwrap();
        assert_eq!(
            load_launcher_settings_from(&path),
            LauncherSettingsStore::default()
        );
        // The unambiguous spellings the sibling stores coerce
        // load as the value they denote: `AutoStart: 1` /
        // `"true"` used to load as the `false` default, so a
        // hand-enabled login item silently never registered.
        for (raw, want) in [
            ("true", true),
            ("1", true),
            ("1.0", true),
            (r#""true""#, true),
            (r#"" True ""#, true),
            (r#""1""#, true),
            ("false", false),
            ("0", false),
            ("0.0", false),
            (r#""false""#, false),
            (r#""0""#, false),
            // The word spellings the settings store loads:
            // `AutoStart: "yes"` used to fall back to `false`,
            // so a hand-enabled login item never registered.
            (r#""yes""#, true),
            (r#""on""#, true),
            (r#""enabled""#, true),
            (r#""no""#, false),
            (r#""off""#, false),
            (r#""disabled""#, false),
        ] {
            fs::write(&path, format!(r#"{{"AutoStart":{raw}}}"#)).unwrap();
            assert_eq!(
                load_launcher_settings_from(&path).auto_start,
                want,
                "stored {raw}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_settings_lossy_preserved_as_bak_on_save() {
        // A valid-shaped but lossy document (a wrong-typed
        // `AutoStart` loads as dropped/defaulted) must be
        // `.bak`-preserved
        // before the first save rewrites it, like the other stores;
        // the corrupt guard alone saw a valid object and let the
        // original spelling be destroyed silently.
        let dir = temp_dir("lossy-bak");
        let path = dir.join("launcher_settings.json");
        let bak = dir.join("launcher_settings.json.bak");
        for original in [
            r#"{"AutoStart":"yes-please"}"#,
            // Case-variant spelling: recognized on load, healed
            // to canonical on save, original preserved.
            r#"{"autostart":true}"#,
            // Shadowed duplicate: the winning value is valid, the
            // shadowed one would still be lost on save.
            r#"{"AutoStart":false,"AutoStart":true}"#,
        ] {
            let _ = fs::remove_file(&bak);
            fs::write(&path, original).unwrap();
            // Load first (the real flow): the save then either
            // deliberately changes the loaded value or heals its
            // spelling, instead of reading as an unchanged save
            // that defers to the document on disk.
            let _ = load_launcher_settings_from(&path);
            save_launcher_settings_to(&path, &LauncherSettingsStore { auto_start: true }).unwrap();
            assert_eq!(fs::read_to_string(&bak).unwrap(), original, "{original}");
            assert!(load_launcher_settings_from(&path).auto_start);
        }

        // A clean document preserves nothing — including a
        // value-preserving coercion (`AutoStart: 1` loads true
        // and heals to the canonical bool on save).
        for original in [r#"{"AutoStart":true}"#, r#"{"AutoStart":1}"#] {
            let _ = fs::remove_file(&bak);
            fs::write(&path, original).unwrap();
            save_launcher_settings_to(&path, &load_launcher_settings_from(&path)).unwrap();
            assert!(!bak.exists(), "{original}");
            assert!(load_launcher_settings_from(&path).auto_start);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_settings_padded_autostart_key() {
        // A padded `" AutoStart "` was foreign: the login item
        // the user enabled silently never registered. One
        // unambiguous padded spelling now loads and heals with
        // no `.bak`; ambiguous spellings stay foreign verbatim
        // and the exact key (when present) wins.
        let dir = temp_dir("padded-autostart");
        let path = dir.join("launcher_settings.json");
        let bak = dir.join("launcher_settings.json.bak");
        fs::write(&path, r#"{" AutoStart ":true,"FutureKey":1}"#).unwrap();
        let store = load_launcher_settings_from(&path);
        assert!(store.auto_start);
        save_launcher_settings_to(&path, &store).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"AutoStart\": true"), "{json}");
        assert!(!json.contains("\" AutoStart \""), "{json}");
        assert!(json.contains("\"FutureKey\""), "{json}");
        assert!(
            !bak.exists(),
            "value-preserving padded heal needs no backup"
        );

        // Exact present: exact wins, padded stays verbatim.
        fs::write(&path, r#"{"AutoStart":false," AutoStart ":true}"#).unwrap();
        let store = load_launcher_settings_from(&path);
        assert!(!store.auto_start);
        save_launcher_settings_to(&path, &store).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\" AutoStart \""), "{json}");
        assert!(!bak.exists());

        // Two padded spellings conflict: neither guessed.
        fs::write(&path, r#"{" AutoStart":true,"AutoStart ":true}"#).unwrap();
        let store = load_launcher_settings_from(&path);
        assert!(!store.auto_start);
        save_launcher_settings_to(&path, &store).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\" AutoStart\""), "{json}");
        assert!(json.contains("\"AutoStart \""), "{json}");
        assert!(!bak.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_settings_unknown_and_case_variant_keys() {
        // Same standard as settings.json: a hand-edited `autostart`
        // is the `AutoStart` key (exact spelling authoritative),
        // healed to canonical on save with the original
        // `.bak`-preserved; genuinely unknown/future keys stay
        // verbatim across a save, including one a foreign writer
        // adds after our load, and need no `.bak`.
        let dir = temp_dir("variant");
        let path = dir.join("launcher_settings.json");
        let bak = dir.join("launcher_settings.json.bak");
        let original = r#"{"autostart":true,"FutureKey":1}"#;
        fs::write(&path, original).unwrap();
        let store = load_launcher_settings_from(&path);
        assert!(store.auto_start);
        save_launcher_settings_to(&path, &store).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"AutoStart\": true"), "{json}");
        assert!(json.contains("\"FutureKey\""), "{json}");
        assert!(!json.contains("\"autostart\""), "{json}");
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);

        // Exact canonical wins over the variant shadow.
        fs::write(&path, r#"{"AutoStart":false,"autostart":true}"#).unwrap();
        assert!(!load_launcher_settings_from(&path).auto_start);

        // Unknown-only: verbatim, no `.bak`; foreign-added unknown
        // key after load survives our save.
        let _ = fs::remove_file(&bak);
        fs::write(&path, r#"{"AutoStart":true,"FutureKey":1}"#).unwrap();
        let store = load_launcher_settings_from(&path);
        fs::write(
            &path,
            r#"{"AutoStart":true,"FutureKey":1,"ForeignAdded":2}"#,
        )
        .unwrap();
        save_launcher_settings_to(&path, &store).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"FutureKey\""), "{json}");
        assert!(json.contains("\"ForeignAdded\""), "{json}");
        assert!(!bak.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_settings_foreign_autostart_edit_after_load_survives_save() {
        // Same standard as the settings per-key merge: an
        // `AutoStart` edit another writer makes after our load
        // must not lose to a save that did not change it in this
        // session; a deliberate session change still wins.
        let dir = temp_dir("foreign-autostart");
        let path = dir.join("launcher_settings.json");
        fs::write(&path, r#"{"AutoStart":false}"#).unwrap();
        let store = load_launcher_settings_from(&path);
        fs::write(&path, r#"{"AutoStart":true,"ForeignKey":1}"#).unwrap();
        // The save reports the merged value it wrote, so the
        // caller can apply that — not its stale in-memory
        // `false` — to the OS login-item registration.
        let effective = save_launcher_settings_to(&path, &store).unwrap();
        assert!(effective, "merged AutoStart must be reported to the caller");
        assert!(load_launcher_settings_from(&path).auto_start);
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("\"ForeignKey\""));

        // Session deliberately flips it back: that change wins
        // over a foreign edit of the same key.
        let store = LauncherSettingsStore { auto_start: false };
        fs::write(&path, r#"{"autostart":true}"#).unwrap();
        save_launcher_settings_to(&path, &store).unwrap();
        assert!(!load_launcher_settings_from(&path).auto_start);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Same lock discipline as `launcher.json`: the
    /// `launcher_settings.json` merge is a read-modify-write, so
    /// its save waits (bounded) for the cross-process store lock
    /// and fails open past the bound instead of hanging or
    /// dropping the write.
    #[cfg(any(unix, windows))]
    #[test]
    fn launcher_settings_save_waits_for_store_lock_and_fails_open() {
        use std::time::Duration;
        let dir = temp_dir("storelock");
        let path = dir.join("launcher_settings.json");
        fs::write(&path, r#"{"AutoStart":false}"#).unwrap();
        let _ = load_launcher_settings_from(&path);

        let holder = crate::launcher::acquire_launcher_store_lock(&path, Duration::from_secs(1))
            .expect("store lock takeable");
        let (tx, rx) = std::sync::mpsc::channel();
        let save_path = path.clone();
        let saver = std::thread::spawn(move || {
            let result = save_launcher_settings_to_with_lock_timeout(
                &save_path,
                &LauncherSettingsStore { auto_start: true },
                Duration::from_secs(10),
            );
            let _ = tx.send(result);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "save must wait while another holder owns the store lock"
        );
        assert!(!load_launcher_settings_from(&path).auto_start);
        drop(holder);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("save completes once the lock is released")
            .unwrap();
        saver.join().unwrap();
        assert!(load_launcher_settings_from(&path).auto_start);

        // Fail-open past a short bound: the write still lands.
        let holder = crate::launcher::acquire_launcher_store_lock(&path, Duration::from_secs(1))
            .expect("store lock retakeable");
        save_launcher_settings_to_with_lock_timeout(
            &path,
            &LauncherSettingsStore { auto_start: false },
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(!load_launcher_settings_from(&path).auto_start);
        drop(holder);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Relative `TryExec` guards resolve the way the desktop
    /// resolves them (verified against GLib): no slash means a
    /// `PATH` lookup, a slash means relative to the session
    /// working directory (normally home) and joined onto `PATH`
    /// directories. A guard found executable in any of those
    /// places — or the standard session locations — never heals;
    /// one found nowhere, or only non-executable, heals like a
    /// stale absolute guard; an unprobeable `PATH` never does.
    #[cfg(unix)]
    #[test]
    fn autostart_relative_try_exec_resolution_and_heal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("autostart-tryexec-rel");
        let home = dir.join("home");
        let cwd = dir.join("cwd");
        let pathbin = dir.join("pathbin");
        for d in [&home, &cwd, &pathbin] {
            fs::create_dir_all(d).unwrap();
        }
        let write_exec = |path: &Path, mode: u32| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let found = |guard: &str, path_var: Option<std::ffi::OsString>| {
            let candidates = autostart_try_exec_candidates(
                Path::new(guard),
                path_var.as_deref(),
                Some(&cwd),
                Some(&home),
            )?;
            let answers: Vec<Option<bool>> = candidates
                .iter()
                .map(|c| Some(autostart_try_exec_executable(c)))
                .collect();
            autostart_try_exec_probe_combine(&answers)
        };
        let path_of = |dirs: &[&Path]| std::env::join_paths(dirs.iter()).ok();

        // No slash: PATH lookup. Found executable there -> no
        // heal; absent everywhere -> heal; present but not
        // executable -> heal.
        write_exec(&pathbin.join("omr-guard-a"), 0o755);
        assert_eq!(found("omr-guard-a", path_of(&[&pathbin])), Some(true));
        assert_eq!(
            found("omr-guard-absent-xyz", path_of(&[&pathbin])),
            Some(false)
        );
        write_exec(&pathbin.join("omr-guard-noexec"), 0o644);
        assert_eq!(found("omr-guard-noexec", path_of(&[&pathbin])), Some(false));
        // A trailing slash (or `/.`) makes the guard a path the
        // desktop resolves nowhere — GLib's program lookup
        // rejects `guard/` even with an executable `guard` in
        // PATH — so it heals like any other stale relative
        // guard, never probes as found via the bare name.
        assert_eq!(found("omr-guard-a/", path_of(&[&pathbin])), Some(false));
        assert_eq!(found("omr-guard-a/.", path_of(&[&pathbin])), Some(false));
        // No slash, not in this process's PATH but in the home
        // bin a session PATH normally carries -> no heal.
        write_exec(&home.join(".local/bin/omr-guard-home"), 0o755);
        assert_eq!(found("omr-guard-home", path_of(&[&pathbin])), Some(true));
        // Empty PATH element means the working directory.
        write_exec(&cwd.join("omr-guard-cwd"), 0o755);
        assert_eq!(
            found(
                "omr-guard-cwd",
                Some(std::ffi::OsString::from(":/nonexistent"))
            ),
            Some(true)
        );

        // Slash: relative to home / working directory, or joined
        // onto a PATH directory.
        write_exec(&home.join("sub/omr-guard-b"), 0o755);
        assert_eq!(found("sub/omr-guard-b", path_of(&[])), Some(true));
        write_exec(&cwd.join("sub/omr-guard-c"), 0o755);
        assert_eq!(found("./sub/omr-guard-c", path_of(&[])), Some(true));
        write_exec(&pathbin.join("sub/omr-guard-d"), 0o755);
        assert_eq!(found("sub/omr-guard-d", path_of(&[&pathbin])), Some(true));
        assert_eq!(
            found("sub/omr-guard-absent-xyz", path_of(&[&pathbin])),
            Some(false)
        );

        // Heal decision over the resolved answer, and the
        // unknown rules: a candidate timeout with no find is
        // unknown, a find beats a timeout, an implausibly long
        // PATH is undecidable.
        assert!(autostart_try_exec_heal_needed(
            true,
            Some(Path::new("omr-guard-absent-xyz")),
            |g| found(g.to_str().unwrap(), path_of(&[&pathbin]))
        ));
        assert!(!autostart_try_exec_heal_needed(
            true,
            Some(Path::new("omr-guard-a")),
            |g| found(g.to_str().unwrap(), path_of(&[&pathbin]))
        ));
        assert_eq!(autostart_try_exec_probe_combine(&[Some(false), None]), None);
        assert_eq!(
            autostart_try_exec_probe_combine(&[None, Some(true)]),
            Some(true)
        );
        let long_path =
            std::env::join_paths((0..300).map(|i| format!("/nonexistent/{i}"))).unwrap();
        assert_eq!(
            autostart_try_exec_candidates(
                Path::new("omr-guard-a"),
                Some(&long_path),
                Some(&cwd),
                Some(&home),
            ),
            None
        );
        // Absolute guard: itself only, unchanged.
        assert_eq!(
            autostart_try_exec_candidates(Path::new("/opt/guard"), None, Some(&cwd), Some(&home),),
            Some(vec![PathBuf::from("/opt/guard")])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression: the `TryExec` candidate scan collected the
    /// whole `PATH` into a `Vec` before checking its length, so
    /// a huge `PATH` was fully materialised at launcher startup
    /// before being declared unprobeable, and duplicate entries
    /// consumed the probe budget (300 repeats of one dir made a
    /// resolvable guard undecidable). The scan is now bounded
    /// like the engine's PATH searches: at most 256 unique dirs
    /// and 4096 entries scanned, duplicates dropped without
    /// consuming the unique budget, order and empty/relative
    /// entries preserved. Past either cap the answer stays
    /// undecidable (`None`, never heals) rather than a
    /// truncated candidate list that could read as stale.
    #[cfg(unix)]
    #[test]
    fn autostart_try_exec_path_scan_is_bounded_and_deduped() {
        let dir = temp_dir("autostart-tryexec-pathbound");
        let home = dir.join("home");
        let cwd = dir.join("cwd");
        let pathbin = dir.join("pathbin");
        for d in [&home, &cwd, &pathbin] {
            fs::create_dir_all(d).unwrap();
        }
        let candidates = |path_var: &std::ffi::OsStr| {
            autostart_try_exec_candidates(
                Path::new("omr-guard-a"),
                Some(path_var),
                Some(&cwd),
                Some(&home),
            )
        };

        // Duplicates within the scanned bound do not consume
        // the unique budget: the real dir after 300 repeats is
        // still reached.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); 300];
        entries.push(pathbin.display().to_string());
        let path_var = std::ffi::OsString::from(entries.join(":"));
        let found = candidates(&path_var).expect("duplicate-flooded PATH stays probeable");
        assert!(found.contains(&pathbin.join("omr-guard-a")), "{found:?}");
        assert_eq!(
            found
                .iter()
                .filter(|c| **c == Path::new("/nonexistent-omr-dup/omr-guard-a"))
                .count(),
            1,
            "{found:?}"
        );

        // Past the unique-dir cap: undecidable, not truncated.
        let entries: Vec<String> = (0..300).map(|i| format!("/nonexistent-omr-{i}")).collect();
        let path_var = std::ffi::OsString::from(entries.join(":"));
        assert_eq!(candidates(&path_var), None);

        // Past the scanned-entries cap (duplicate flood):
        // undecidable, and the scan stops there instead of
        // materialising the whole value.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); 5000];
        entries.push(pathbin.display().to_string());
        let path_var = std::ffi::OsString::from(entries.join(":"));
        assert_eq!(candidates(&path_var), None);

        // Empty and relative entries keep their meaning and
        // order; only exact duplicates are dropped.
        let path_var = std::ffi::OsString::from(":/opt/bin:relative:/opt/bin::relative");
        let found = candidates(&path_var).expect("normal PATH probeable");
        let tail: Vec<&PathBuf> = found
            .iter()
            .filter(|c| c.starts_with(&home) || c.starts_with(&cwd) || c.starts_with("/opt/bin"))
            .collect();
        assert_eq!(
            tail,
            vec![
                &home.join(".local/bin/omr-guard-a"),
                &home.join("bin/omr-guard-a"),
                &home.join("omr-guard-a"),
                &cwd.join("omr-guard-a"),
                &PathBuf::from("/opt/bin/omr-guard-a"),
                &home.join("relative/omr-guard-a"),
                &cwd.join("relative/omr-guard-a"),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// End-to-end on the Linux entry shape: healing an entry the
    /// user scoped to desktops including this one preserves the
    /// `OnlyShowIn`/`NotShowIn` restriction instead of widening
    /// the entry to every desktop; the plain Settings-OK rewrite
    /// still writes the unrestricted entry.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_heal_preserves_desktop_restriction() {
        let dir = temp_dir("autostart-heal-restriction");
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        for (entry, preserved) in [
            (
                "[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;KDE;\nExec=/nonexistent-old/launcher\n",
                "OnlyShowIn=GNOME;KDE;",
            ),
            (
                "[Desktop Entry]\nType=Application\nNotShowIn=XFCE;\nExec=\n",
                "NotShowIn=XFCE;",
            ),
        ] {
            fs::write(&path, entry).unwrap();
            let reg = linux_autostart_registration(entry, current, &["GNOME"]);
            assert!(
                reg.exec_broken || reg.target.as_deref() != Some(current),
                "{entry:?}"
            );
            assert!(reg.desktop_restriction.is_some(), "{entry:?}");
            // The heal rewrite itself (what startup applies).
            apply_auto_start_linux_in_with_restriction(
                &dir,
                None,
                current,
                true,
                reg.desktop_restriction.as_ref(),
            )
            .unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains(preserved), "{text}");
            let reg = linux_autostart_registration(&text, current, &["GNOME"]);
            assert!(!reg.exec_broken, "{text}");
            assert_eq!(reg.target.as_deref(), Some(current));
            assert!(reg.desktop_restriction.is_some(), "{text}");
            // Still scoped away from a desktop the user excluded.
            let excluded_desktop: &[&str] = &["XFCE"];
            assert_eq!(
                linux_autostart_registration(&text, current, excluded_desktop),
                AutostartRegistration::default(),
                "{text}"
            );
            // Settings OK (plain rewrite) drops the restriction:
            // the explicit re-register action.
            apply_auto_start_linux_in(&dir, None, current, true).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("OnlyShowIn"), "{text}");
            assert!(!text.contains("NotShowIn"), "{text}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// An entry whose `[Desktop Entry]` group header is not in
    /// the exact form the desktop recognises (spaces inside the
    /// brackets, a trailing comment, a doubled/misplaced BOM,
    /// or no group at all)
    /// is not an entry the desktop autostarts, and its keys —
    /// above all an `OnlyShowIn` restriction — sit outside any
    /// group this reader can carry over faithfully. Classifying
    /// it broken would heal-rewrite it as a plain every-desktop
    /// entry, dropping the restriction and enabling an
    /// autostart the desktop never ran; like an unreadable
    /// entry, it must be left exactly as found.
    #[test]
    fn linux_autostart_unrecognised_group_header_never_heals() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        for entry in [
            "[ Desktop Entry ]\nType=Application\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry] # note\nType=Application\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
            "\u{feff}\u{feff}[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
            " \u{feff}[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
            "Type=Application\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
            "[Desktop Action quit]\nName=Quit\nExec=/nonexistent-old/launcher\n",
            "",
        ] {
            assert_eq!(
                linux_autostart_registration(entry, current, &["GNOME"]),
                AutostartRegistration::default(),
                "{entry:?}"
            );
        }
    }

    /// A spaced group header beside a real `[Desktop Entry]`
    /// is a different, inert group (spaces are part of the
    /// name), so the heal carry-over must keep it verbatim —
    /// not merge its keys into the healed entry, and not
    /// normalise a spaced action group into a live one. A
    /// space-only group name is likewise valid and carried,
    /// while a tab in a group name rejects the whole file on
    /// the desktop, so such an entry never heals.
    #[test]
    fn linux_autostart_spaced_group_carried_verbatim_not_merged() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let entry = "[Desktop Entry]\nType=Application\n\
                     Exec=/nonexistent-old/launcher\n\
                     [ Desktop Entry ]\nX-Custom=spaced\nOnlyShowIn=KDE;\n\
                     [ Desktop Action quit ]\nName=Quit\nExec=/bin/false\n\
                     [ ]\nX-Custom=blank\n";
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        assert_eq!(
            reg.target.as_deref(),
            Some(Path::new("/nonexistent-old/launcher"))
        );
        let restriction = reg.desktop_restriction.as_ref().expect("restriction");
        assert_eq!(restriction.only_show_in, None, "{restriction:?}");
        assert!(
            restriction.user_keys.iter().all(|(k, _)| k != "X-Custom"),
            "{restriction:?}"
        );
        let group_names: Vec<&str> = restriction
            .extra_groups
            .iter()
            .map(|(name, _, _)| name.as_str())
            .collect();
        assert_eq!(
            group_names,
            [" Desktop Entry ", " Desktop Action quit ", " "],
            "{restriction:?}"
        );
        // The spaced group's keys stay inside it, inert.
        assert!(
            restriction.extra_groups[0]
                .1
                .contains(&("X-Custom".to_string(), "spaced".to_string())),
            "{restriction:?}"
        );
        let entry = "[Desktop Entry]\nType=Application\n\
                     Exec=/nonexistent-old/launcher\n[Bad\tGroup]\nName=Y\n";
        assert_eq!(
            linux_autostart_registration(entry, current, &["GNOME"]),
            AutostartRegistration::default(),
            "{entry:?}"
        );
    }

    /// Duplicate launch-deciding keys with different values:
    /// GLib keeps the last, the systemd autostart generator
    /// keeps the first, so the entry may be live or scoped
    /// under one launcher and broken under the other — never
    /// heal it. Identical duplicates agree everywhere and
    /// still heal, as does a duplicated `Hidden` (last-wins
    /// in both parsers).
    #[test]
    fn linux_autostart_conflicting_duplicate_key_never_heals() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        for entry in [
            "[Desktop Entry]\nType=Application\nExec=/opt/other/launcher\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\nExec=/nonexistent-old/launcher\nExec=/opt/other/launcher\n",
            "[Desktop Entry]\nType=Application\nOnlyShowIn=KDE;\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Link\nType=Application\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\nTryExec=/gone/guard\nTryExec=/bin/true\nExec=/nonexistent-old/launcher\n",
            // A repeated group header merges, so the conflict
            // is the same across two `[Desktop Entry]` groups.
            "[Desktop Entry]\nType=Application\nExec=/opt/other/launcher\n[Desktop Entry]\nExec=/nonexistent-old/launcher\n",
        ] {
            assert_eq!(
                linux_autostart_registration(entry, current, &["GNOME"]),
                AutostartRegistration::default(),
                "{entry:?}"
            );
        }
        for entry in [
            "[Desktop Entry]\nType=Application\nExec=/nonexistent-old/launcher\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\nHidden=true\nHidden=false\nExec=/nonexistent-old/launcher\n",
        ] {
            let reg = linux_autostart_registration(entry, current, &["GNOME"]);
            assert_eq!(
                reg.target.as_deref(),
                Some(Path::new("/nonexistent-old/launcher")),
                "{entry:?}"
            );
        }
    }

    /// An empty or invalid-escape `TryExec` guard is ignored by
    /// the desktop (verified against GLib: the entry still
    /// shows and launches), so it must not classify the entry
    /// broken — that heal would steal a healthy entry naming
    /// another live copy and repoint it at this exe. The `Exec`
    /// classification proceeds as if no guard were present, and
    /// a heal triggered by the `Exec` itself still preserves
    /// the included-here restriction, dropping only the guard
    /// the desktop never read.
    #[test]
    fn linux_autostart_unparseable_try_exec_guard_is_ignored() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        for guard in ["TryExec=\n", "TryExec=  \n", "TryExec=/opt/a\\$b/guard\n"] {
            let entry = format!(
                "[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\n\
                 Exec=/opt/other/launcher\n{guard}"
            );
            let reg = linux_autostart_registration(&entry, current, &["GNOME"]);
            assert!(!reg.exec_broken, "{entry:?}");
            assert_eq!(
                reg.target.as_deref(),
                Some(Path::new("/opt/other/launcher"))
            );
            assert_eq!(reg.try_exec, None, "{entry:?}");
            // A broken Exec behind the same guard still heals,
            // scope preserved, unread guard not carried.
            let entry =
                format!("[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\nExec=\n{guard}");
            let reg = linux_autostart_registration(&entry, current, &["GNOME"]);
            assert!(reg.exec_broken, "{entry:?}");
            let restriction = reg.desktop_restriction.as_ref().expect("restriction");
            assert_eq!(restriction.only_show_in.as_deref(), Some("GNOME;"));
            assert!(
                restriction.user_keys.iter().all(|(k, _)| k != "TryExec"),
                "{restriction:?}"
            );
        }
    }

    /// A structurally malformed entry — a line that is neither
    /// comment, header nor `key=value`, an empty key, a
    /// malformed header — is rejected whole by the desktop's
    /// keyfile parser (verified against GLib), so it autostarts
    /// nothing and keys this reader cannot place may scope it.
    /// Healing it would enable an entry that never ran, widened
    /// past that invisible restriction; like an unreadable
    /// entry it stays exactly as found. Shapes the parser
    /// accepts (comments, blank lines, dotted/spaced custom
    /// keys) still classify, as do the BOM / pre-header-key
    /// shapes systemd reads by their in-group keys (see
    /// `linux_autostart_bom_and_pre_header_keys_read_as_systemd`).
    #[test]
    fn linux_autostart_malformed_entry_never_heals() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        for entry in [
            "garbage line\n[Desktop Entry]\nType=Application\nExec=/nonexistent-old/launcher\n",
            "; a comment\n[Desktop Entry]\nType=Application\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\nnot a key line\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\n; a comment\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\n=value\nExec=/nonexistent-old/launcher\n",
            "[Desktop Entry]\nType=Application\nExec=/nonexistent-old/launcher\n[Desktop Action x] junk\nName=Y\n",
            "[Desktop Entry]\nType=Application\nExec=/nonexistent-old/launcher\n[Desktop Action x]\ngarbage\n",
            "[Desktop Entry] junk\n[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\nExec=/nonexistent-old/launcher\n",
        ] {
            assert_eq!(
                linux_autostart_registration(entry, current, &["GNOME"]),
                AutostartRegistration::default(),
                "{entry:?}"
            );
        }
        let entry = "# note\n\n[Desktop Entry]\nType=Application\n\
                     OnlyShowIn=GNOME;\nX.Custom Key=value\n\
                     Exec=/nonexistent-old/launcher\n";
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        assert_eq!(
            reg.target.as_deref(),
            Some(Path::new("/nonexistent-old/launcher"))
        );
        assert!(reg.desktop_restriction.is_some(), "{reg:?}");
    }

    /// A leading UTF-8 BOM and `key=value` lines before the
    /// first group header: GLib rejects such a file whole, but
    /// the systemd autostart generator strips/ignores them and
    /// runs the entry by its in-group keys (verified against
    /// both parsers, including that pre-header
    /// `OnlyShowIn`/`Hidden`/`Exec`/`TryExec`/`Type` change
    /// nothing there). Reading them as systemd does means: a
    /// healthy entry is left exactly as found (never rewritten
    /// just to strip the BOM, so a live copy it names is not
    /// stolen), a disabled one probes disabled (the BOM used
    /// to hide `Hidden=true` from the probe, showing the
    /// checkbox checked), an entry scoped away from this
    /// desktop by its in-group restriction still never heals,
    /// and a stale one heals into a plain entry every desktop
    /// agrees on with the in-group restriction preserved and
    /// the inert pre-header keys dropped.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_bom_and_pre_header_keys_read_as_systemd() {
        let dir = temp_dir("autostart-heal-bom");
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);

        // Healthy (current exe, and a live other copy): no
        // broken flag, target as written — nothing to heal.
        for entry in [
            "\u{feff}[Desktop Entry]\nType=Application\nExec=/opt/new/openrecorder-launcher\n",
            "\u{feff}# note\n[Desktop Entry]\nType=Application\nExec=/opt/other/launcher\n",
            "X-Foo=bar\n[Desktop Entry]\nType=Application\nExec=/opt/other/launcher\n",
        ] {
            let reg = linux_autostart_registration(entry, current, &["GNOME"]);
            assert!(!reg.exec_broken, "{entry:?}");
            assert!(reg.target.is_some(), "{entry:?}");
            assert!(autostart_entry_enabled(entry), "{entry:?}");
        }
        // Disabled in-group behind a BOM: probes disabled and
        // never heals, however stale the Exec.
        let entry = "\u{feff}[Desktop Entry]\nType=Application\nHidden=true\n\
                     Exec=/nonexistent-old/launcher\n";
        assert!(!autostart_entry_enabled(entry), "{entry:?}");
        assert_eq!(
            linux_autostart_registration(entry, current, &["GNOME"]),
            AutostartRegistration::default(),
            "{entry:?}"
        );
        // In-group restriction excluding this desktop: never
        // heals, BOM or not; pre-header keys scope nothing.
        let entry = "\u{feff}[Desktop Entry]\nType=Application\nOnlyShowIn=KDE;\n\
                     Exec=/nonexistent-old/launcher\n";
        assert_eq!(
            linux_autostart_registration(entry, current, &["GNOME"]),
            AutostartRegistration::default(),
            "{entry:?}"
        );

        // Stale, scoped to this desktop in-group, with inert
        // pre-header keys that must not scope, disable or
        // repoint it: heals, restriction preserved, healed
        // text carries no BOM and no pre-header keys.
        let entry = "\u{feff}OnlyShowIn=KDE;\nHidden=true\nExec=/opt/other/launcher\n\
                     [Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;KDE;\n\
                     X-Custom-Thing=keep-me\nExec=/nonexistent-old/launcher\n";
        assert!(autostart_entry_enabled(entry), "{entry:?}");
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        assert_eq!(
            reg.target.as_deref(),
            Some(Path::new("/nonexistent-old/launcher")),
            "{entry:?}"
        );
        let restriction = reg.desktop_restriction.as_ref().expect("restriction");
        assert_eq!(restriction.only_show_in.as_deref(), Some("GNOME;KDE;"));
        apply_auto_start_linux_in_with_restriction(
            &dir,
            None,
            current,
            true,
            reg.desktop_restriction.as_ref(),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.starts_with('\u{feff}'), "{text}");
        for preserved in [
            "OnlyShowIn=GNOME;KDE;\n",
            "X-Custom-Thing=keep-me\n",
            "Exec=/opt/new/openrecorder-launcher\n",
        ] {
            assert!(text.contains(preserved), "{preserved:?} in {text}");
        }
        assert!(!text.contains("Hidden="), "{text}");
        let healed = linux_autostart_registration(&text, current, &["GNOME"]);
        assert!(!healed.exec_broken, "{text}");
        assert_eq!(healed.target.as_deref(), Some(current));
        assert_eq!(
            linux_autostart_registration(&text, current, &["XFCE"]),
            AutostartRegistration::default(),
            "{text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The desktop resolves a `TryExec` guard by execute access
    /// on a non-directory (GLib's program lookup), not by
    /// regular-file-plus-any-execute-bit: an executable FIFO
    /// guard counts as found there, so probing it as stale
    /// would heal away a live entry; a directory never counts.
    #[cfg(target_os = "linux")]
    #[test]
    fn autostart_try_exec_probe_matches_desktop_access_check() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("autostart-tryexec-access");
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("guard-fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        fs::set_permissions(&fifo, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(autostart_try_exec_executable(&fifo));
        let subdir = dir.join("guard-dir");
        fs::create_dir_all(&subdir).unwrap();
        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!autostart_try_exec_executable(&subdir));
        let plain = dir.join("guard-plain");
        fs::write(&plain, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!autostart_try_exec_executable(&plain));
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(autostart_try_exec_executable(&plain));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The two heal triggers compose: a healthy `Exec` behind a
    /// relative `TryExec` guard that resolves nowhere the
    /// desktop looks heals (the desktop skips the entry), the
    /// rewrite drops only the stale guard, and the included-here
    /// `OnlyShowIn`/`NotShowIn` scope and other user keys survive
    /// it — the entry must not come back widened to desktops the
    /// user excluded. The same guard resolving in `PATH` heals
    /// nothing, and a live/unknown guard is kept across a heal
    /// triggered for another reason.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_stale_relative_try_exec_heal_preserves_restriction() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("autostart-heal-tryexec-restriction");
        let home = dir.join("home");
        let pathbin = dir.join("pathbin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&pathbin).unwrap();
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        let entry = "[Desktop Entry]\nType=Application\n\
                     OnlyShowIn=GNOME;KDE;\nNotShowIn=XFCE;\n\
                     X-Custom-Thing=keep-me\n\
                     TryExec=omr-guard-absent-xyz\n\
                     Exec=/opt/new/openrecorder-launcher\n";
        fs::write(&path, entry).unwrap();
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        // Healthy Exec, relative guard: only the guard can heal.
        assert!(!reg.exec_broken, "{entry}");
        assert_eq!(reg.target.as_deref(), Some(current));
        assert_eq!(
            reg.try_exec.as_deref(),
            Some(Path::new("omr-guard-absent-xyz"))
        );
        let restriction = reg.desktop_restriction.as_ref().expect("restriction");
        assert_eq!(restriction.only_show_in.as_deref(), Some("GNOME;KDE;"));
        assert_eq!(restriction.not_show_in.as_deref(), Some("XFCE;"));

        let guard_found = |path_var: &std::ffi::OsStr| {
            let candidates = autostart_try_exec_candidates(
                reg.try_exec.as_deref().unwrap(),
                Some(path_var),
                Some(&dir),
                Some(&home),
            )
            .expect("probeable PATH");
            let answers: Vec<Option<bool>> = candidates
                .iter()
                .map(|c| Some(autostart_try_exec_executable(c)))
                .collect();
            autostart_try_exec_probe_combine(&answers)
        };
        let path_var = std::env::join_paths([&pathbin]).unwrap();

        // Guard absent from PATH (and everywhere else the
        // desktop looks): heal, dropping only the guard.
        let found = guard_found(&path_var);
        assert_eq!(found, Some(false));
        assert!(autostart_try_exec_heal_needed(
            true,
            reg.try_exec.as_deref(),
            |_| found
        ));
        let heal_restriction =
            autostart_restriction_for_heal(reg.desktop_restriction.as_ref(), Some(found));
        apply_auto_start_linux_in_with_restriction(
            &dir,
            None,
            current,
            true,
            heal_restriction.as_ref(),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for preserved in [
            "OnlyShowIn=GNOME;KDE;\n",
            "NotShowIn=XFCE;\n",
            "X-Custom-Thing=keep-me\n",
            "Exec=/opt/new/openrecorder-launcher\n",
        ] {
            assert!(text.contains(preserved), "{preserved:?} in {text}");
        }
        assert!(!text.contains("TryExec"), "{text}");
        // Healed entry is healthy here, still scoped away from
        // the excluded desktop, still included on the other
        // listed one.
        let healed = linux_autostart_registration(&text, current, &["GNOME"]);
        assert!(!healed.exec_broken, "{text}");
        assert_eq!(healed.target.as_deref(), Some(current));
        assert_eq!(healed.try_exec, None);
        assert!(healed.desktop_restriction.is_some(), "{text}");
        assert_eq!(
            linux_autostart_registration(&text, current, &["XFCE"]),
            AutostartRegistration::default(),
            "{text}"
        );
        assert!(
            linux_autostart_registration(&text, current, &["KDE"])
                .desktop_restriction
                .is_some(),
            "{text}"
        );

        // The same relative guard resolving executable in PATH
        // heals nothing; and across a heal for another reason a
        // live or unknown guard is kept, scope included.
        let guard = pathbin.join("omr-guard-absent-xyz");
        fs::write(&guard, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
        let found = guard_found(&path_var);
        assert_eq!(found, Some(true));
        assert!(!autostart_try_exec_heal_needed(
            true,
            reg.try_exec.as_deref(),
            |_| found
        ));
        for found in [Some(Some(true)), Some(None), None] {
            let kept = autostart_restriction_for_heal(reg.desktop_restriction.as_ref(), found)
                .expect("restriction kept");
            assert_eq!(kept.only_show_in.as_deref(), Some("GNOME;KDE;"));
            assert!(
                kept.user_keys
                    .iter()
                    .any(|(k, v)| k == "TryExec" && v == "omr-guard-absent-xyz"),
                "{found:?} {kept:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Healing an entry the user gated/delayed with
    /// desktop-specific keys preserves those keys (and the
    /// `OnlyShowIn` scope) instead of rewriting it ungated and
    /// undelayed; the plain Settings-OK rewrite still drops
    /// them.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_heal_preserves_gating_keys() {
        let dir = temp_dir("autostart-heal-gating");
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        let entry = "[Desktop Entry]\nType=Application\nOnlyShowIn=GNOME;\n\
                     X-KDE-autostart-condition=ksmserver:General:loginMode:default\n\
                     X-GNOME-Autostart-Delay=10\nX-LXQt-Need-Tray=true\n\
                     Exec=/nonexistent-old/launcher\n";
        fs::write(&path, entry).unwrap();
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        assert_eq!(
            reg.target.as_deref(),
            Some(Path::new("/nonexistent-old/launcher"))
        );
        assert!(reg.desktop_restriction.is_some());
        apply_auto_start_linux_in_with_restriction(
            &dir,
            None,
            current,
            true,
            reg.desktop_restriction.as_ref(),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for preserved in [
            "OnlyShowIn=GNOME;",
            "X-KDE-autostart-condition=ksmserver:General:loginMode:default",
            "X-GNOME-Autostart-Delay=10",
            "X-LXQt-Need-Tray=true",
        ] {
            assert!(text.contains(preserved), "{text}");
        }
        let reg = linux_autostart_registration(&text, current, &["GNOME"]);
        assert!(!reg.exec_broken, "{text}");
        assert_eq!(reg.target.as_deref(), Some(current));
        assert!(reg.desktop_restriction.is_some(), "{text}");
        // Settings OK (plain rewrite) drops the gating keys:
        // the explicit re-register action.
        apply_auto_start_linux_in(&dir, None, current, true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("X-KDE-autostart-condition"), "{text}");
        assert!(!text.contains("X-GNOME-Autostart-Delay"), "{text}");
        assert!(!text.contains("X-LXQt-Need-Tray"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Healing preserves the user's other desktop keys, not
    /// just the restriction/gating set: unknown `X-…` keys,
    /// localised strings, categories/keywords, a custom
    /// name/comment/icon/terminal (winning over the canonical
    /// values, never duplicating them), a parseable `TryExec`
    /// guard and `Actions` with their `[Desktop Action …]`
    /// groups. Keys that would disable the healed entry or
    /// bypass its `Exec` and an unparseable guard are not
    /// resurrected; duplicates keep the last
    /// value, once.
    #[test]
    fn linux_autostart_heal_preserves_user_keys() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let entry = "[Desktop Entry]\n\
                     Type=Application\n\
                     Name=My Launcher\n\
                     Name[vi]=Trình chạy của tôi\n\
                     Comment[vi]=Chạy khi đăng nhập\n\
                     Icon=my-custom-icon\n\
                     Categories=Utility;Accessibility;\n\
                     Keywords=hotkey;macro\\;recorder;\n\
                     StartupWMClass=my-launcher\n\
                     Terminal=true\n\
                     X-Custom-Thing=first\n\
                     X-Custom-Thing=second\n\
                     X-Empty=\n\
                     TryExec=/usr/bin/my-guard\n\
                     Actions=quit;\n\
                     Hidden=false\n\
                     DBusActivatable=true\n\
                     X-systemd-skip=true\n\
                     X-Bad-Escape=bad\\qvalue\n\
                     Exec=/nonexistent-old/launcher\n\
                     [Desktop Action quit]\n\
                     Name=Quit\n\
                     Name[vi]=Thoát\n\
                     Exec=/nonexistent-old/launcher --quit\n";
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        assert_eq!(
            reg.target.as_deref(),
            Some(Path::new("/nonexistent-old/launcher"))
        );
        assert_eq!(
            reg.try_exec.as_deref(),
            Some(Path::new("/usr/bin/my-guard"))
        );
        let restriction = reg.desktop_restriction.as_ref().expect("user keys");
        let text = autostart_desktop_entry_text_with_restriction(
            current,
            Some(Path::new("/data/icons/managed.png")),
            Some(restriction),
        );
        for preserved in [
            "Name=My Launcher\n",
            "Name[vi]=Trình chạy của tôi\n",
            "Comment[vi]=Chạy khi đăng nhập\n",
            // No user `Comment`: the canonical one is emitted.
            "Comment=Start the OpenMacroRecorder hotkey launcher at login\n",
            "Icon=my-custom-icon\n",
            "Categories=Utility;Accessibility;\n",
            "Keywords=hotkey;macro\\;recorder;\n",
            "StartupWMClass=my-launcher\n",
            "Terminal=true\n",
            "X-Custom-Thing=second\n",
            "X-Empty=\n",
            "TryExec=/usr/bin/my-guard\n",
            "Actions=quit;\n",
            // Carried verbatim: dropping it would let the
            // systemd generator start an entry the user kept
            // out of that path.
            "X-systemd-skip=true\n",
            "[Desktop Action quit]\n",
            "Exec=/nonexistent-old/launcher --quit\n",
            "Exec=/opt/new/openrecorder-launcher\n",
            "X-GNOME-Autostart-enabled=true\n",
        ] {
            assert!(text.contains(preserved), "{preserved:?} in {text}");
        }
        for dropped in [
            "Name=OpenMacroRecorder Hotkey Launcher",
            "Icon=/data/icons/managed.png",
            "Terminal=false",
            "X-Custom-Thing=first",
            "Hidden=",
            "DBusActivatable",
            "X-Bad-Escape",
        ] {
            assert!(!text.contains(dropped), "{dropped:?} in {text}");
        }
        // No duplicate key within a group (the action group's
        // `Name`/`Exec` are its own).
        let entry_group = text.split("[Desktop Action").next().unwrap();
        for key in [
            "Name",
            "Comment",
            "Icon",
            "Terminal",
            "Exec",
            "X-Custom-Thing",
        ] {
            let count = entry_group
                .lines()
                .filter(|line| line.split('=').next() == Some(key))
                .count();
            assert_eq!(count, 1, "{key} in {text}");
        }
        // The healed entry reads back healthy, enabled, and
        // carrying the same user configuration (a second heal
        // would rewrite it identically).
        assert!(autostart_entry_enabled(&text), "{text}");
        let reg = linux_autostart_registration(&text, current, &["GNOME"]);
        assert!(!reg.exec_broken, "{text}");
        assert_eq!(reg.target.as_deref(), Some(current));
        assert_eq!(reg.desktop_restriction.as_ref(), Some(restriction));

        // An unparseable/empty guard is ignored by the desktop
        // and never carried (the broken `Exec` is what heals
        // here); a plain entry of our own writing
        // (canonical name/comment/terminal, managed icon path)
        // carries nothing at all.
        for guard in ["TryExec=\n", "TryExec=/opt/a\\$b/guard\n"] {
            let reg = linux_autostart_registration(
                &format!("[Desktop Entry]\nType=Application\nExec=\n{guard}"),
                current,
                &["GNOME"],
            );
            assert!(reg.exec_broken, "{guard:?}");
            assert_eq!(reg.desktop_restriction, None, "{guard:?}");
        }
        let own = autostart_desktop_entry_text(
            current,
            Some(Path::new(
                "/home/u/.local/share/icons/hicolor/128x128/apps/open-macro-recorder-launcher.png",
            )),
        );
        let reg = linux_autostart_registration(&own, current, &["GNOME"]);
        assert_eq!(reg.desktop_restriction, None, "{own}");

        // A later canonical/empty occurrence supersedes an
        // earlier custom one (last key wins): the healed entry
        // must not resurrect the superseded custom value.
        let reg = linux_autostart_registration(
            "[Desktop Entry]\nType=Application\nName=Custom Name\n\
             Name=OpenMacroRecorder Hotkey Launcher\nTerminal=true\n\
             Terminal=false\nName[vi]=Tuỳ chỉnh\nName[vi]=\nExec=\n",
            current,
            &["GNOME"],
        );
        assert_eq!(reg.desktop_restriction, None);

        // User configuration too large to carry faithfully is
        // never healed (and so never silently stripped).
        let huge = format!(
            "[Desktop Entry]\nType=Application\nX-Custom={}\nExec=\n",
            "x".repeat(5000)
        );
        assert_eq!(
            linux_autostart_registration(&huge, current, &["GNOME"]),
            AutostartRegistration::default()
        );
    }

    /// User configuration the heal must neither resurrect nor
    /// strip, beyond the plain custom keys: GLib boolean
    /// spellings of the disabling keys probe disabled (never
    /// healed back on), a MATE-scoped disable and a
    /// `Terminal=1` survive the rewrite verbatim, a malformed
    /// last duplicate supersedes an earlier custom value
    /// instead of resurrecting it, the launcher's
    /// `nominimize` argument rides along with the healed
    /// `Exec`, and mere serialisation variants (key order,
    /// spacing around `=`, duplicate keys with the current
    /// program last, an action group before the entry group)
    /// never trigger a rewrite of a healthy entry.
    #[test]
    fn linux_autostart_heal_respects_user_disable_spellings_and_args() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        // Disabled in GLib boolean spelling: probe off, and the
        // registration never classifies broken, whatever Exec
        // says — the heal cannot turn it back on.
        for disabled in [
            "[Desktop Entry]\nType=Application\nHidden=1\nExec=\n",
            "[Desktop Entry]\nType=Application\nX-GNOME-Autostart-enabled=0\nExec=/gone/launcher\n",
            "[Desktop Entry]\nType=Application\nHidden=true\nHidden=1\nExec=\n",
        ] {
            assert!(!autostart_entry_enabled(disabled), "{disabled:?}");
            assert_eq!(
                linux_autostart_registration(disabled, current, &["GNOME"]),
                AutostartRegistration::default(),
                "{disabled:?}"
            );
        }
        // The enabled spellings still probe on.
        for enabled in [
            "[Desktop Entry]\nHidden=0\nExec=/gone/launcher\n",
            "[Desktop Entry]\nX-GNOME-Autostart-enabled=1\nExec=/gone/launcher\n",
        ] {
            assert!(autostart_entry_enabled(enabled), "{enabled:?}");
        }

        // Scoped/gating user settings survive a stale-Exec heal
        // verbatim; a malformed last duplicate drops the
        // earlier custom value rather than resurrecting it.
        let entry = "[Desktop Entry]\nType=Application\n\
                     X-MATE-Autostart-enabled=false\n\
                     X-MATE-Autostart-Phase=Applications\n\
                     Terminal=1\n\
                     Name=My Launcher\nName=Bad\\qName\n\
                     Exec=/gone/launcher nominimize\n\
                     [Desktop Action quit]\nName=Quit\nName=Bad\\q\n";
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        assert_eq!(reg.target.as_deref(), Some(Path::new("/gone/launcher")));
        let restriction = reg.desktop_restriction.as_ref().expect("user keys");
        assert!(restriction.exec_nominimize);
        let text = autostart_desktop_entry_text_with_restriction(current, None, Some(restriction));
        for preserved in [
            "X-MATE-Autostart-enabled=false\n",
            "X-MATE-Autostart-Phase=Applications\n",
            "Terminal=1\n",
            "Exec=/opt/new/openrecorder-launcher nominimize\n",
        ] {
            assert!(text.contains(preserved), "{preserved:?} in {text}");
        }
        assert!(!text.contains("My Launcher"), "{text}");
        assert!(!text.contains("Name=Quit"), "{text}");
        assert!(
            text.contains("Name=OpenMacroRecorder Hotkey Launcher\n"),
            "{text}"
        );
        // Idempotent: the healed entry carries the same
        // restriction, nominimize included.
        let reg = linux_autostart_registration(&text, current, &["GNOME"]);
        assert_eq!(reg.target.as_deref(), Some(current));
        assert_eq!(reg.desktop_restriction.as_ref(), Some(restriction));

        // `nominimize` alone (no other user configuration)
        // still counts as something to carry, and only as the
        // first argument: a later one is a usage error the
        // heal repairs by dropping it.
        let reg = linux_autostart_registration(
            "[Desktop Entry]\nType=Application\nExec=/gone/launcher nominimize\n",
            current,
            &["GNOME"],
        );
        assert!(reg.desktop_restriction.is_some_and(|r| r.exec_nominimize));
        let reg = linux_autostart_registration(
            "[Desktop Entry]\nType=Application\nExec=/gone/launcher --bogus nominimize\n",
            current,
            &["GNOME"],
        );
        assert_eq!(reg.desktop_restriction, None);

        // Serialisation variants of a healthy entry: no heal.
        // Spacing around `=`, keys out of canonical order, and
        // an action group first. A duplicate `Exec` whose last
        // value names the current program is not a mere
        // variant, though: GLib keeps the last value but the
        // systemd autostart generator keeps the first, so the
        // entry is ambiguous and likewise never healed (see
        // `linux_autostart_conflicting_duplicate_key_never_heals`).
        let healthy = "[Desktop Action quit]\nName=Quit\nExec=/opt/new/openrecorder-launcher\n\
                       [Desktop Entry]\nExec = /gone/launcher\n\
                       X-GNOME-Autostart-enabled = true\nHidden = false\n\
                       Type = Application\nExec=/opt/new/openrecorder-launcher\n";
        assert!(autostart_entry_enabled(healthy));
        let reg = linux_autostart_registration(healthy, current, &["GNOME"]);
        assert!(!reg.exec_broken, "{healthy}");
        assert_eq!(reg.target, None);
        assert!(!autostart_heal_needed(
            true,
            reg.target.as_deref(),
            current,
            false
        ));
    }

    /// Healing preserves `#` comment lines verbatim, in the
    /// group they sat in: the user's notes and commented-out
    /// configuration survive, commented-out disabling/`Exec`
    /// keys stay commented out (never resurrected), and a
    /// comment that cannot be carried within the caps declines
    /// the heal instead of being silently dropped. Blank lines
    /// are formatting only and are not preserved.
    #[test]
    fn linux_autostart_heal_preserves_comment_lines() {
        let current = Path::new("/opt/new/openrecorder-launcher");
        let entry = "# my autostart notes\n\
                     # second preamble line\n\
                     [Desktop Entry]\n\
                     Type=Application\n\
                     # delay below: the tray is slow\n\
                     X-GNOME-Autostart-Delay=5\n\
                     #Hidden=true\n\
                     # Exec=/old/launcher --flag  (commented out)\n\
                     #DBusActivatable=true\n\
                     \x20 # indented note, trailing space \n\
                     # delay below: the tray is slow\n\
                     \n\
                     Exec=/nonexistent-old/launcher\n\
                     [Desktop Action quit]\n\
                     # quit action note\n\
                     Name=Quit\n\
                     Exec=/nonexistent-old/launcher --quit\n";
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        let restriction = reg.desktop_restriction.as_ref().expect("comments");
        let text = autostart_desktop_entry_text_with_restriction(current, None, Some(restriction));
        // Preamble comments stay before the header, entry
        // comments inside the entry, action comments inside
        // the action group; duplicates are kept, in order.
        assert!(
            text.starts_with("# my autostart notes\n# second preamble line\n[Desktop Entry]\n"),
            "{text}"
        );
        for preserved in [
            "#Hidden=true\n",
            "# Exec=/old/launcher --flag  (commented out)\n",
            "#DBusActivatable=true\n",
            "  # indented note, trailing space \n",
            "[Desktop Action quit]\n# quit action note\nName=Quit\n",
            "Exec=/opt/new/openrecorder-launcher\n",
        ] {
            assert!(text.contains(preserved), "{preserved:?} in {text}");
        }
        assert_eq!(
            text.matches("# delay below: the tray is slow\n").count(),
            2,
            "{text}"
        );
        // Commented-out keys are not resurrected as active
        // ones, blank lines are gone, and the healed entry
        // reads back enabled and healthy carrying exactly the
        // same restriction (a second heal rewrites it
        // identically).
        assert!(
            !text
                .lines()
                .any(|line| line.starts_with("Hidden=") || line.starts_with("DBusActivatable=")),
            "{text}"
        );
        assert!(!text.contains("\n\n"), "{text}");
        assert!(autostart_entry_enabled(&text), "{text}");
        let reg = linux_autostart_registration(&text, current, &["GNOME"]);
        assert!(!reg.exec_broken, "{text}");
        assert_eq!(reg.desktop_restriction.as_ref(), Some(restriction));

        // Comments alone (no user keys at all) are still
        // carried. A comment inside a group whose header the
        // desktop's parser rejects is not: that entry is
        // malformed whole and never heals (see
        // `linux_autostart_malformed_entry_never_heals`).
        let reg = linux_autostart_registration(
            "[Desktop Entry]\nType=Application\n# only a note\nExec=\n",
            current,
            &["GNOME"],
        );
        assert!(reg.exec_broken);
        let restriction = reg.desktop_restriction.as_ref().expect("comments only");
        let text = autostart_desktop_entry_text_with_restriction(current, None, Some(restriction));
        assert!(
            text.starts_with("[Desktop Entry]\n# only a note\n"),
            "{text}"
        );
        assert_eq!(
            linux_autostart_registration(
                "[Bad [Group]]\n# note in a bad group\n\
                 [Desktop Entry]\nType=Application\nExec=\n",
                current,
                &["GNOME"],
            ),
            AutostartRegistration::default()
        );

        // A comment at the length cap is carried; one past
        // it, too many comments, or a control character in a
        // comment declines the heal rather than dropping the
        // note (the entry is left exactly as found).
        let at_cap = format!(
            "[Desktop Entry]\nType=Application\n#{}\nExec=\n",
            "x".repeat(4095)
        );
        let reg = linux_autostart_registration(&at_cap, current, &["GNOME"]);
        assert!(reg.exec_broken);
        assert!(reg.desktop_restriction.is_some());
        let over_cap = format!(
            "[Desktop Entry]\nType=Application\n#{}\nExec=\n",
            "x".repeat(4096)
        );
        assert_eq!(
            linux_autostart_registration(&over_cap, current, &["GNOME"]),
            AutostartRegistration::default()
        );
        let many = format!(
            "[Desktop Entry]\nType=Application\n{}Exec=\n",
            "# note\n".repeat(257)
        );
        assert_eq!(
            linux_autostart_registration(&many, current, &["GNOME"]),
            AutostartRegistration::default()
        );
        assert_eq!(
            linux_autostart_registration(
                "[Desktop Entry]\nType=Application\n# bad\u{7}note\nExec=\n",
                current,
                &["GNOME"]
            ),
            AutostartRegistration::default()
        );
    }

    /// End-to-end: the heal rewrite on disk keeps the user's
    /// keys; the plain Settings-OK rewrite still drops them
    /// (the explicit re-register action).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_heal_rewrite_keeps_user_keys_on_disk() {
        let dir = temp_dir("autostart-heal-user-keys");
        let current = Path::new("/opt/new/openrecorder-launcher");
        let path = dir.join(AUTOSTART_DESKTOP_FILE);
        let entry = "# my notes\n[Desktop Entry]\nType=Application\n\
                     # keep the custom icon\n\
                     Name[vi]=Trình chạy\nCategories=Utility;\n\
                     X-Custom-Thing=keep-me\nIcon=my-custom-icon\n\
                     Exec=/nonexistent-old/launcher\n";
        fs::write(&path, entry).unwrap();
        let reg = linux_autostart_registration(entry, current, &["GNOME"]);
        apply_auto_start_linux_in_with_restriction(
            &dir,
            None,
            current,
            true,
            reg.desktop_restriction.as_ref(),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for preserved in [
            "# my notes",
            "# keep the custom icon",
            "Name[vi]=Trình chạy",
            "Categories=Utility;",
            "X-Custom-Thing=keep-me",
            "Icon=my-custom-icon",
            "Exec=/opt/new/openrecorder-launcher",
        ] {
            assert!(text.contains(preserved), "{preserved:?} in {text}");
        }
        apply_auto_start_linux_in(&dir, None, current, true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("X-Custom-Thing"), "{text}");
        assert!(!text.contains("# my notes"), "{text}");
        assert!(!text.contains("Name[vi]"), "{text}");
        assert!(!text.contains("my-custom-icon"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn heal_autostart_log_renders_bounded_error_line() {
        // The startup heal failure is log-only and its error can
        // embed the executable path verbatim: it must go through
        // the bounded escaped-line helper, never a verbatim error
        // interpolation that could forge log lines. Needles are
        // assembled so this test's own source does not match.
        let src = include_str!("launcher_dialogs.rs");
        let verbatim = concat!("cannot heal autostart entry: {", "e}");
        assert_eq!(src.matches(verbatim).count(), 0);
        let bounded = concat!(
            "cannot heal autostart entry: {}",
            "\",\n                crate::file_drop::path_notice_line"
        );
        assert_eq!(src.matches(bounded).count(), 1);
    }
}
