//! Hotkey-macro-launcher model — implementation of `MacroHotkey`,
//! `MacroHotkeyCollection` and the launcher's `Settings`/`Program` bits
//! (the reference design `MacroLauncher/MacroRecorder/{MacroHotkey,
//! MacroHotkeyCollection,Settings,Program}.cs`).
//!
//! behaviour compatibility notes:
//! - Assignments are UNCAPPED in-session (`Add` has no limit; only
//!   the registry delete loop is bounded at 256 and the write loop
//!   emits every entry). Load alone caps at
//!   [`MAX_LAUNCHER_ENTRIES`] as a pathological-file guard.
//! - `RegisterAllHotkeys` registers only non-empty, enabled entries;
//!   `UnregisterAllHotkeys` unregisters everything (used around edit and
//!   playback — see `launcher_runtime.rs`).
//! - `MainForm` reads `Settings.StartMinimized` (`StartLauncherMinimized`
//!   registry value, default **true**) and suppresses it when the first
//!   command-line arg is `nominimize` (`Program.Main` checks
//!   `GetCommandLineArgs()[1]`).
//! - `btnPlay`/hotkey press funnel into `MacroHotkey.Replay`:
//!   `File.Exists(path)` gate, unregister all, play, dispose,
//!   re-register. (`lstHotKeys_DoubleClick` opens the editor.)
//!
//! internal notes (see docs/internal design notes):
//! - Registry `HKCU\Software\OpenMacroRecorder` `Hotkey{n}*` values
//!   -> JSON at `<config dir>/OpenMacroRecorder/launcher.json`
//!   ([`launcher_path`]), same convention as `settings_store.rs`
//!   (`settings.json`/`recent.json`). The C# key names are preserved as
//!   JSON field names (`Hotkeys[].Key|Modifier|Path|Enabled`,
//!   `StartLauncherMinimized`) so a future Windows import can map 1:1.
//!   The launcher shares the recorder's registry key in C#, so the JSON
//!   store deliberately sits next to `settings.json` in the same dir.
//! - `StartLauncherMinimized` default stays `true` (C# registry default);
//!   `AutoStart` (the `...\CurrentVersion\Run` key) is implemented in
//!   `launcher_dialogs.rs` (Windows Run key, macOS LaunchAgents plist,
//!   Linux no-op).

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use openrecorder_engine::settings_store::config_dir;

#[cfg(test)]
use crate::LauncherRow;
use openrecorder_engine::primitives::hotkey_chords_collide;
use openrecorder_engine::settings::Settings;
use openrecorder_engine::{keys_representation, HotkeyModifiers};

/// `SaveHotkeysToRegistry` deletes stale `Hotkey1`..`Hotkey255`
/// values before writing (the delete loop runs `num < 256`), but
/// `Add`/load/save have NO entry cap — kept for documentation/tests.
pub const MAX_HOTKEYS: usize = 255;

/// Load-time safety cap on persisted entries. The specified load is
/// uncapped, but a hand-edited or sync-duplicated `launcher.json`
/// with tens of thousands of entries hangs startup: `register_all`'s
/// per-entry `chord_held` scan is quadratic (50k enabled entries
/// measured ~17s) and every row refresh clones the whole list. The
/// cap is far above any usable list — a VK byte × 4 modifier bits
/// allows at most 4096 distinct chords, and real lists hold dozens —
/// so a normal file loads unchanged; only a pathological one is
/// truncated (first entries win, warning on stderr).
pub const MAX_LAUNCHER_ENTRIES: usize = openrecorder_engine::settings_store::MAX_LAUNCHER_ENTRIES;

const LAUNCHER_FILE: &str = openrecorder_engine::settings_store::LAUNCHER_FILE;

/// `<config>/OpenMacroRecorder/launcher.json`.
pub fn launcher_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(LAUNCHER_FILE))
}

/// One `Hotkey{n}` registry value set — implementation of `MacroHotkey` minus the
/// the desktop UI `Control`/`Hotkey` plumbing (that lives in
/// `launcher_runtime.rs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct HotkeyEntry {
    /// Windows VK code (`Hotkey{n}key`; `Keys` enum value). 0 = empty,
    /// matching `Hotkey.Empty` — such rows can't be registered or played
    /// (`RegisterAllHotkeys` skips `KeyCode == 0`).
    #[serde(rename = "Key")]
    pub vk: i32,
    /// `Hotkey.HotkeyModifiers` flags (Alt=1, Control=2, Shift=4, Win=8) —
    /// same bit values as `crate::hotkey::MOD_*` and
    /// `openrecorder_engine::primitives::HotkeyModifiers`.
    pub modifier: i32,
    /// `Hotkey{n}path` — `.mcr` file path verbatim (may be relative;
    /// replay resolves it against the process CWD, while relative
    /// PLAY MACRO children inside it anchor to its folder first).
    /// A `PathBuf`, not a `String`: a macro file
    /// name may be non-UTF-8 (legal on Unix; unpaired surrogates on
    /// Windows), and browse/drop must store and replay the file
    /// actually named instead of rejecting it or baking in U+FFFD.
    /// Display surfaces use [`HotkeyEntry::path_display`] (lossy);
    /// the JSON store keeps the plain-string spelling for UTF-8
    /// paths and a tagged byte/unit array otherwise (see
    /// `entry_path_serde`).
    #[serde(with = "entry_path_serde")]
    pub path: PathBuf,
    /// `Hotkey{n}enabled` — the list checkbox; toggling registers or
    /// unregisters the OS hotkey (`MacroHotkey.IsEnabled` setter).
    pub enabled: bool,
    /// Runtime-only `Hotkey.Registered` flag — whether THIS entry's
    /// chord currently holds an OS registration. Not persisted (the
    /// C# flag is likewise runtime state rebuilt by `RegisterAllHotkeys`
    /// at startup).
    #[serde(skip)]
    pub registered: bool,
    /// Unknown/future per-entry keys, carried verbatim with the
    /// entry (a newer version's field must survive this version's
    /// load + save-on-close, like foreign keys in settings.json;
    /// deleting the entry deletes them with it). Case-variant
    /// spellings of the known fields never land here — load
    /// recognizes them as the field and the save heals them to
    /// the canonical spelling.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for HotkeyEntry {
    /// `new MacroHotkey(windowControl)` — `(Keys)0`, no modifiers,
    /// empty path, `isEnabled: true`.
    fn default() -> Self {
        Self {
            vk: 0,
            modifier: 0,
            path: PathBuf::new(),
            enabled: true,
            registered: false,
            extra: serde_json::Map::new(),
        }
    }
}

/// A launcher hotkey VK is a byte code (0 = unbound), same rule the
/// settings hotkeys and compiled-EXE trailer sanitize to: anything
/// outside `0..=255` is hand-edited/foreign-store garbage that can
/// never register (row renders a truncated `"Ctrl+"`, EditHotkey
/// shows `"None"`/`"?"` yet OK wrote it back, macOS even reported
/// it registered). The LWin/RWin codes (91/92) are the same class:
/// capture clears a bare Win press and can never produce them, the
/// capture control renders them as `"None"` (modifiers included),
/// yet a stored 91/92 committed back untouched and armed the Win
/// key itself — an invisible binding. Drop either alone to
/// unbound — path/enabled/modifiers and valid entries (incl. OEM
/// codes and deliberate `vk=0` rows) survive per-field.
pub(crate) fn sanitize_hotkey_vk(vk: i32) -> i32 {
    if (0..=255).contains(&vk) && vk != 91 && vk != 92 {
        vk
    } else {
        0
    }
}

/// Whether `path` carries an embedded NUL in its native spelling.
/// No filesystem allows NUL in a path, so such a spelling (hand-
/// edited/imported store, tagged unit array with a 0 unit, registry
/// value) can never name a macro file: replay's `File.Exists` gate
/// refuses it forever while the row still arms its chord.
pub(crate) fn entry_path_has_nul(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().contains(&0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().any(|u| u == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().contains('\0')
    }
}

/// Heal a NUL-bearing entry path to the empty path, per-field like
/// [`sanitize_hotkey_vk`] and the undecodable-path fallback: the
/// binding (vk/modifier/enabled/unknown keys) survives for the user
/// to re-point at a real macro, instead of the whole entry being
/// dropped or the garbage spelling being re-saved forever. Valid
/// paths (including deliberate empty and non-UTF-8 names) pass
/// through verbatim.
pub(crate) fn sanitize_entry_path(path: &mut PathBuf) {
    if entry_path_has_nul(path) {
        path.clear();
    }
}

/// Lexically strip trailing separators (and a trailing
/// separator+`.` ) from a path spelling: `a.mcr/`, `a.mcr//` and
/// `a.mcr/.` all become `a.mcr`. Roots keep their separator
/// (`/`, `//`, a Windows drive root) — there it is the path.
/// Off Windows only `/` is a separator, so a literal
/// backslash-named file keeps its name. Verbatim throughout: a
/// non-UTF-8 name heals by its native units, never through the
/// lossy spelling. Purely lexical, probes nothing; callers
/// decide whether the healed spelling may replace the spelled
/// one (see [`HotkeyEntry::replay_path`]).
pub(crate) fn heal_trailing_separator_path(path: &Path) -> PathBuf {
    fn is_separator(unit: u32) -> bool {
        unit == u32::from(b'/') || (cfg!(windows) && unit == u32::from(b'\\'))
    }
    fn heal_units(units: &mut Vec<u32>) {
        loop {
            if units.len() > 1 && is_separator(*units.last().unwrap()) {
                let trimmed = &units[..units.len() - 1];
                // Keep a root's separator: all-separator (`//`),
                // or a drive root (`C:` left behind by `C:\\`).
                if trimmed.iter().all(|&u| is_separator(u))
                    || (trimmed.len() == 2 && trimmed[1] == u32::from(b':'))
                {
                    break;
                }
                units.pop();
                continue;
            }
            if units.len() > 2
                && *units.last().unwrap() == u32::from(b'.')
                && is_separator(units[units.len() - 2])
            {
                let trimmed = &units[..units.len() - 2];
                // A drive root's `.` (`C:\\.`) stays: healing it
                // would leave the drive-relative `C:`.
                if trimmed.len() == 2 && trimmed[1] == u32::from(b':') {
                    break;
                }
                units.truncate(units.len() - 2);
                continue;
            }
            break;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut units: Vec<u32> = path
            .as_os_str()
            .as_bytes()
            .iter()
            .map(|&b| u32::from(b))
            .collect();
        heal_units(&mut units);
        let bytes: Vec<u8> = units.iter().map(|&u| u as u8).collect();
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut units: Vec<u32> = path.as_os_str().encode_wide().map(u32::from).collect();
        heal_units(&mut units);
        let wide: Vec<u16> = units.iter().map(|&u| u as u16).collect();
        PathBuf::from(std::ffi::OsString::from_wide(&wide))
    }
    #[cfg(not(any(unix, windows)))]
    {
        match path.to_str() {
            Some(text) => {
                let mut units: Vec<u32> = text.chars().map(u32::from).collect();
                heal_units(&mut units);
                PathBuf::from(
                    units
                        .iter()
                        .filter_map(|&u| char::from_u32(u))
                        .collect::<String>(),
                )
            }
            None => path.to_path_buf(),
        }
    }
}

/// Rejection text when a launcher entry chord equals the main
/// window's Record chord, in the voice of the Settings hotkey
/// conflict messages.
pub const RECORD_CHORD_CONFLICT_MESSAGE: &str =
    "Sorry, you can't assign the same hotkey to a launcher entry and 'Record'. \
     Choose a different hotkey, or change the 'Record' hotkey in Settings first.";

/// Same rejection for the main window's Step-by-step chord.
pub const STEP_CHORD_CONFLICT_MESSAGE: &str =
    "Sorry, you can't assign the same hotkey to a launcher entry and 'Step-by-step play'. \
     Choose a different hotkey, or change the 'Step-by-step play' hotkey in Settings first.";

/// Same rejection for a distinct Abort-record chord (see
/// [`main_hotkey_conflict`] for when that chord is exempt).
pub const ABORT_REC_CHORD_CONFLICT_MESSAGE: &str =
    "Sorry, you can't assign the same hotkey to a launcher entry and 'Abort record'. \
     Choose a different hotkey, or change the 'Abort record' hotkey in Settings first.";

/// Why an enabled launcher entry must not arm `(vk, modifier)`, if
/// it collides with a main-window hotkey: Record and Step-by-step
/// are armed by the recorder whenever its window is open and are
/// never armed by the launcher, so an entry on either chord is
/// first-wins against the recorder process — one side silently
/// never fires, or the macro launches where Record/step was meant.
/// Play/Pause and Abort-playback are deliberately exempt: launcher
/// entries unregister for a launcher run, so reusing those chords
/// is the idle-launches / playing-pauses-or-aborts behaviour.
/// Abort-record shares the Abort-playback default chord, so while
/// the two coincide an entry on that chord is the same dual use
/// and stays exempt; once Abort-record is moved to a distinct
/// chord there is no dual use left — the entry would hold the
/// chord the recorder arms to stop recording, so pressing it
/// would launch the macro mid-recording instead of stopping, and
/// the stop hotkey would silently never fire. A distinct
/// Abort-record chord therefore conflicts like Record. Chords
/// compare by effective form (alias VK spellings and stray
/// modifier bits collide, the Win bit distinguishes), and an
/// unbound chord conflicts with nothing.
pub fn main_hotkey_conflict(vk: i32, modifier: i32, settings: &Settings) -> Option<&'static str> {
    let mods = HotkeyModifiers(modifier);
    if hotkey_chords_collide(vk, mods, settings.record_key, settings.record_key_mod) {
        Some(RECORD_CHORD_CONFLICT_MESSAGE)
    } else if hotkey_chords_collide(
        vk,
        mods,
        settings.step_by_step_play_key,
        settings.step_by_step_play_key_mod,
    ) {
        Some(STEP_CHORD_CONFLICT_MESSAGE)
    } else if hotkey_chords_collide(vk, mods, settings.abort_rec_key, settings.abort_rec_key_mod)
        && !hotkey_chords_collide(
            settings.abort_rec_key,
            settings.abort_rec_key_mod,
            settings.abort_play_key,
            settings.abort_play_key_mod,
        )
    {
        Some(ABORT_REC_CHORD_CONFLICT_MESSAGE)
    } else {
        None
    }
}

impl HotkeyEntry {
    /// `MacroHotkey.TextRepresentation` -> `Hotkey.GetStringRepresentation`
    /// (NOT `Hotkey.ToString`): no `"(none)"` shortcut, and vk 48-57
    /// (D0-D9, IL-verified `bgt.un` bound) loses its first char — an
    /// empty chord displays as `"None"`.
    pub fn hotkey_display(&self) -> String {
        keys_representation(self.vk, HotkeyModifiers(self.modifier))
    }

    /// `Hotkey.Empty` (`(int)KeyCode == 0`).
    pub fn is_empty(&self) -> bool {
        self.vk == 0
    }

    /// The file replay should read for this entry: the stored
    /// spelling verbatim, except a trailing-separator spelling of
    /// an existing file (`a.mcr/`, `a.mcr//`, `a.mcr/.` — stored
    /// by hand-edit/import, or an unchecked failed-OK assignment)
    /// heals read-side to the file it names, mirroring the
    /// engine's read-side path resolution. The spelled form stats
    /// as ENOTDIR, so without this such an entry could not replay
    /// until it was opened in Edit Hotkey and OK'd once. Heal
    /// only when the healed spelling really is a file: a
    /// directory, missing name, root, or (off Windows) literal
    /// backslash-named file keeps its exact spelled form and its
    /// prior verdict. Read-side only — the stored spelling,
    /// enabled state and unknown keys are never rewritten here;
    /// Edit Hotkey's OK is what persists the healed spelling.
    pub fn replay_path(&self) -> Cow<'_, Path> {
        if self.path.is_file() {
            return Cow::Borrowed(&self.path);
        }
        let healed = heal_trailing_separator_path(&self.path);
        if healed.as_os_str() != self.path.as_os_str() && healed.is_file() {
            Cow::Owned(healed)
        } else {
            Cow::Borrowed(&self.path)
        }
    }

    /// `MacroHotkey.Replay`'s `File.Exists(Macropath)` gate, on
    /// [`Self::replay_path`] so the gate and the read that follows
    /// name the same file. Deliberately NOT bounded like the
    /// startup probes: this runs once per explicit Play/hotkey
    /// press on the very file the user asked to run, and the
    /// `.mcr` read follows immediately — a timeout-as-missing
    /// answer would silently refuse a macro on a merely slow
    /// share without making the read any safer.
    pub fn macro_file_exists(&self) -> bool {
        !self.path.as_os_str().is_empty() && self.replay_path().is_file()
    }

    /// Lossy spelling for display-only surfaces (list row, edit
    /// field, warnings): a non-UTF-8 name shows U+FFFD there, while
    /// [`HotkeyEntry::path`] itself stays verbatim for replay.
    pub fn path_display(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// List-row label: one bounded escaped line, so a stored entry
    /// path with a newline/bidi/zero-width char or extreme length
    /// cannot forge, reorder or overflow its row. Display only —
    /// the edit field keeps [`Self::path_display`] verbatim and
    /// replay/sort/search keep using the verbatim path.
    pub fn path_label(&self) -> String {
        crate::dialog_text::bounded_title_path_line(&self.path_display())
    }
}

/// JSON spelling of one entry path. UTF-8 paths keep the historical
/// plain-string form (`"Path": "a.mcr"`), so existing stores load
/// unchanged and ordinary entries never change format. A non-UTF-8
/// path cannot be a JSON string without mangling, so it is stored
/// as a platform-tagged unit array — `{"unix": [<bytes>]}` on Unix,
/// `{"windows": [<UTF-16 units>]}` on Windows — which round-trips
/// verbatim on the platform that wrote it. A foreign tag (a store
/// synced from another OS) does not decode here: the lenient load
/// falls back to the empty path for that field and the lossy-store
/// guard `.bak`-preserves the original before any save, rather than
/// guessing at another platform's encoding.
mod entry_path_serde {
    use std::path::PathBuf;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(path: &PathBuf, ser: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => ser.serialize_str(text),
            None => super::entry_path_to_json(path).serialize(ser),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<PathBuf, D::Error> {
        let value = serde_json::Value::deserialize(de)?;
        super::entry_path_from_json(&value)
            .ok_or_else(|| serde::de::Error::custom("undecodable launcher entry path"))
    }
}

/// Upper bound on a tagged path's unit count — far above any real
/// path, so a hand-edited pathological array cannot make load
/// allocate unboundedly.
const MAX_ENTRY_PATH_UNITS: usize = 1 << 20;

/// The JSON value [`entry_path_serde`] writes for `path` (plain
/// string when UTF-8, tagged unit array otherwise).
fn entry_path_to_json(path: &Path) -> serde_json::Value {
    if let Some(text) = path.to_str() {
        return serde_json::Value::String(text.to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        serde_json::json!({ "unix": path.as_os_str().as_bytes() })
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        serde_json::json!({ "windows": units })
    }
    #[cfg(not(any(unix, windows)))]
    {
        // No non-UTF-8 path model on other platforms; the lossy
        // spelling is the best available (unreachable in practice:
        // `to_str` above already handled every representable name).
        serde_json::Value::String(path.to_string_lossy().into_owned())
    }
}

/// Inverse of [`entry_path_to_json`] for the lenient store load:
/// `None` for a wrong-typed value, a foreign platform tag, or an
/// over-long/garbage unit array (the field then falls back to its
/// default and the store counts as lossy).
fn entry_path_from_json(value: &serde_json::Value) -> Option<PathBuf> {
    if let Some(text) = value.as_str() {
        return Some(PathBuf::from(text));
    }
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    // A padded platform tag (`{" unix ": [...]}`) is the same
    // tag hand-edited; the lone key cannot be ambiguous.
    let tagged = |tag: &str| {
        map.get(tag).or_else(|| {
            map.iter()
                .find(|(key, _)| key.trim() == tag && key.as_str() != tag)
                .map(|(_, value)| value)
        })
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let units = tagged("unix")?.as_array()?;
        if units.len() > MAX_ENTRY_PATH_UNITS {
            return None;
        }
        let bytes: Option<Vec<u8>> = units
            .iter()
            .map(|u| u.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect();
        return Some(PathBuf::from(std::ffi::OsString::from_vec(bytes?)));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let units = tagged("windows")?.as_array()?;
        if units.len() > MAX_ENTRY_PATH_UNITS {
            return None;
        }
        let wide: Option<Vec<u16>> = units
            .iter()
            .map(|u| u.as_u64().and_then(|n| u16::try_from(n).ok()))
            .collect();
        return Some(PathBuf::from(std::ffi::OsString::from_wide(&wide?)));
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Persisted launcher state — the `Hotkey{n}*` registry values plus
/// `StartLauncherMinimized`, as one JSON document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherStore {
    /// Ordered assignment list (registry `Hotkey1..n`, list order).
    #[serde(rename = "Hotkeys")]
    pub entries: Vec<HotkeyEntry>,
    /// `StartLauncherMinimized` — C# registry default is `true`, so the
    /// field defaults to `true` here too (see [`default_start_minimized`]).
    #[serde(rename = "StartLauncherMinimized", default = "default_start_minimized")]
    pub start_minimized: bool,
}

fn default_start_minimized() -> bool {
    true
}

impl Default for LauncherStore {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            start_minimized: default_start_minimized(),
        }
    }
}

impl LauncherStore {
    /// Load from the platform path ([`launcher_path`]). Missing file,
    /// unreadable file or parse error all yield defaults — same
    /// fallbacks as `settings_store` loads. Entries are capped at
    /// [`MAX_LAUNCHER_ENTRIES`] (see its doc).
    pub fn load() -> Self {
        match launcher_path() {
            Some(path) => {
                // E1-style one-time import: a missing or corrupt
                // `launcher.json` on Windows means first run of the
                // port — pull `Hotkey{n}*` from
                // `HKCU\Software\OpenMacroRecorder` (the
                // specified's ONLY store) once and persist to JSON so
                // later loads stay file-backed. Off Windows the
                // import returns `None` and this is a plain load.
                // "Corrupt" for the registry-import shadow check means
                // the file is absent OR its top level is not a JSON
                // object. Entry-level damage no longer counts —
                // `load_from`'s per-element lenient parse (53i) keeps
                // the valid `Hotkeys[]` rows and
                // `StartLauncherMinimized`, matching the specified
                // per-registry-value reads where one bad value never
                // wipes its siblings.
                let shadowed = match openrecorder_engine::read_store_text(&path) {
                    Ok(text) => openrecorder_engine::parse_store_value(&text)
                        .map_or(true, |v| !v.is_object()),
                    Err(_) => true,
                };
                if shadowed {
                    // `StartLauncherMinimized` lives in the same HKCU
                    // key — seed it too so a first run picks up the
                    // specified's minimized setting even when no
                    // `Hotkey{n}*` values exist to import.
                    let minimized =
                        openrecorder_engine::settings_store::import_windows_launcher_minimized();
                    if let Some(rows) =
                        openrecorder_engine::settings_store::import_windows_launcher_hotkeys()
                    {
                        if rows.len() > MAX_LAUNCHER_ENTRIES {
                            openrecorder_engine::err_line!(
                                "warning: launcher hotkeys truncated to \
                                 {MAX_LAUNCHER_ENTRIES} entries ({} imported)",
                                rows.len()
                            );
                        }
                        let mut store = LauncherStore {
                            entries: rows
                                .into_iter()
                                .take(MAX_LAUNCHER_ENTRIES)
                                .map(|(vk, modifier, path, enabled)| HotkeyEntry {
                                    vk: sanitize_hotkey_vk(vk),
                                    modifier: modifier & 0xF,
                                    path: {
                                        let mut path = path;
                                        sanitize_entry_path(&mut path);
                                        path
                                    },
                                    enabled,
                                    ..HotkeyEntry::default()
                                })
                                .collect(),
                            start_minimized: minimized.unwrap_or_else(default_start_minimized),
                            ..LauncherStore::default()
                        };
                        migrate_entry_paths(&mut store.entries);
                        // Imported values were never loaded from
                        // this file: drop any stale merge base so
                        // the save writes the import whole, like
                        // the settings registry import.
                        clear_launcher_snapshot(&path);
                        let _ = store.save_to(&path);
                        return store;
                    }
                    if let Some(minimized) = minimized {
                        let mut store = Self::load_from(&path);
                        store.start_minimized = minimized;
                        let _ = store.save_to(&path);
                        return store;
                    }
                }
                Self::load_from(&path)
            }
            None => Self::default(),
        }
    }

    pub fn load_from(path: &Path) -> Self {
        let store = match openrecorder_engine::read_store_text(path) {
            Ok(text) => parse_store_lenient(&text),
            Err(_) => LauncherStore::default(),
        };
        // Record the merge base for the next save (see
        // `merge_launcher_store`): known-key/entry edits another
        // writer makes after this load must not lose to a
        // whole-store save of parts this session never touched.
        record_launcher_snapshot(path, &store);
        store
    }

    /// Write to the platform path, creating the config dir. Returns the
    /// I/O error (the specified `SaveHotkeysToRegistry` swallows registry errors;
    /// surfacing them matches `settings_store::save_settings`).
    ///
    /// This is the `MainForm_FormClosing` write: JSON +
    /// `StartLauncherMinimized` export (via [`Self::save_store`]) PLUS
    /// the HKCU `Hotkey{n}*` sync — `SaveHotkeysToRegistry` is the
    /// only writer of those values and runs only on close, so
    /// `commit_settings` uses [`Self::save_store`] instead.
    pub fn save(&self) -> io::Result<()> {
        let Some(path) = launcher_path() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no platform config directory",
            ));
        };
        // Both registry exports describe the merged document just
        // written — foreign edits the merge kept included — and
        // run while the store lock is still held, so a second
        // copy cannot write and export a newer state that this
        // copy's export then overwrites with its older merge
        // (no-op off Windows).
        self.save_to_with_export(&path, LAUNCHER_STORE_LOCK_TIMEOUT, |merged| {
            openrecorder_engine::settings_store::export_windows_launcher_minimized(
                merged.start_minimized,
            );
            openrecorder_engine::settings_store::export_windows_launcher_hotkeys(
                &merged
                    .entries
                    .iter()
                    .map(|e| {
                        (
                            sanitize_hotkey_vk(e.vk),
                            e.modifier & 0xF,
                            e.path.clone(),
                            e.enabled,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
        })?;
        Ok(())
    }

    /// JSON store + `StartLauncherMinimized` export only — the
    /// SettingsForm OK path. The `Settings` setter writes
    /// `StartLauncherMinimized` (same HKCU key) immediately, but
    /// `Hotkey{n}*` values are only written by `SaveHotkeysToRegistry`
    /// on `FormClosing`, so the hotkey export is deferred to
    /// [`Self::save`] (no-op off Windows either way).
    /// Returns the merged store that was written, so callers can
    /// adopt values a foreign edit contributed instead of keeping
    /// their stale in-memory copy.
    pub fn save_store(&self) -> io::Result<LauncherStore> {
        match launcher_path() {
            Some(path) => self.save_to_with_export(&path, LAUNCHER_STORE_LOCK_TIMEOUT, |merged| {
                // Same HKCU key also carries `StartLauncherMinimized` —
                // exported from the merged document, under the store
                // lock, like the hotkey export in [`Self::save`]
                // (no-op off Windows).
                openrecorder_engine::settings_store::export_windows_launcher_minimized(
                    merged.start_minimized,
                );
            }),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no platform config directory",
            )),
        }
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        self.save_to_with_lock_timeout(path, LAUNCHER_STORE_LOCK_TIMEOUT)
            .map(|_| ())
    }

    /// [`Self::save_to`] with an explicit store-lock wait, so
    /// tests can exercise contention and the fail-open bound
    /// without waiting out the production timeout. Returns the
    /// merged store that was written.
    fn save_to_with_lock_timeout(
        &self,
        path: &Path,
        lock_timeout: Duration,
    ) -> io::Result<LauncherStore> {
        self.save_to_with_export(path, lock_timeout, |_| {})
    }

    /// Save, then run `export` on the merged store while the
    /// store lock is still held. The registry exports that mirror
    /// this document must see the merged state (foreign edits the
    /// merge kept included), and running them after the lock was
    /// released let a second copy's newer write+export land in
    /// between, only for this copy's older export to overwrite
    /// it. The exports are bounded best-effort writes, and a
    /// waiter past its bound fails open, so holding the lock
    /// across them cannot hang another copy indefinitely.
    fn save_to_with_export(
        &self,
        path: &Path,
        lock_timeout: Duration,
        export: impl FnOnce(&LauncherStore),
    ) -> io::Result<LauncherStore> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                crate::config_dir::ensure_app_config_dir(dir)?;
            }
        }
        // The merge below is a read-modify-write: two copies
        // saving together could each merge from the document
        // before the other's commit, and the later rename would
        // lose the earlier copy's changes even though both
        // merged correctly against what they read. Hold the
        // cross-process store lock across preserve + merge +
        // write + snapshot so this app's own saves serialise.
        // Fail-open (see `acquire_launcher_store_lock`): past
        // the bound the save proceeds unlocked with a warning
        // rather than hanging the UI or dropping the write.
        let _lock = acquire_launcher_store_lock(path, lock_timeout);
        if _lock.is_none() {
            openrecorder_engine::err_line!(
                "warning: launcher store lock unavailable for {}; saving unlocked",
                path.display()
            );
        }
        // A syntactically valid store can still load LOSSY (dropped
        // non-object elements, defaulted garbage fields,
        // case-variant spellings the save heals, entries past the
        // load cap): the save-on-close then
        // used to destroy that content with no trace, since the
        // corrupt-store guard saw a valid document. Preserve the
        // original as `.bak` whenever the file on disk would not
        // round-trip through the lenient load; a clean file (the
        // normal case, including legitimate in-app deletions)
        // preserves nothing.
        // The predicate lives in the engine, shared with the
        // shared writer, so a direct write that never ran this
        // preserve step is judged the same way.
        openrecorder_engine::settings_store::preserve_store_before_save(
            path,
            openrecorder_engine::StoreShape::Object,
            openrecorder_engine::settings_store::launcher_document_is_lossy,
        );
        // Serialize a sanitized clone (caller untouched), mirroring
        // the settings save-side sanitize: an in-memory garbage
        // chord must not let the app itself mint `Key:999999` /
        // unmasked-modifier keys into the store.
        let mut sanitized = self.clone();
        for entry in &mut sanitized.entries {
            entry.vk = sanitize_hotkey_vk(entry.vk);
            entry.modifier &= 0xF;
            sanitize_entry_path(&mut entry.path);
        }
        // Three-way merge against the current disk document, so
        // known-key/entry edits another writer made after our
        // load survive the parts this session did not change
        // (see `merge_launcher_store`).
        let merged = merge_launcher_store(path, &sanitized);
        let json = serde_json::to_string_pretty(&merged)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // Foreign/future top-level keys stay verbatim (per-entry
        // ones already ride along in `HotkeyEntry::extra`); a
        // case-variant spelling is healed away, not merged.
        let json = merge_foreign_top_keys(path, &["Hotkeys", "StartLauncherMinimized"], json);
        openrecorder_engine::write_json_atomic(path, &json)?;
        // The file now holds `merged`; the merge base is OUR
        // store, not `merged` — unchanged parts may carry foreign
        // values this session must keep deferring to on the next
        // save, and a save -> revert -> save sequence must write
        // the reverted value (same rule as the settings merge).
        record_launcher_snapshot(path, &sanitized);
        export(&merged);
        Ok(merged)
    }
}

/// How long a launcher store save waits for another copy's
/// commit before proceeding without the lock (see
/// [`acquire_launcher_store_lock`]). A commit is a re-read, a
/// merge and one atomic replace of a small file, so a healthy
/// holder releases in well under this; the bound only caps the
/// delay when a holder is stopped or wedged on a hung
/// filesystem. Same bound as the scheduler store lock.
pub(crate) const LAUNCHER_STORE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// Advisory lock serialising this app's own launcher store
/// read-modify-writes across processes (`launcher.json` in
/// [`LauncherStore::save_to`], `launcher_settings.json` in
/// `launcher_dialogs::save_launcher_settings_to`), held only
/// for the preserve/merge/replace. Same shape as the scheduler
/// store lock: on Unix an exclusive `flock` on the directory
/// containing the store (so both launcher stores also exclude
/// each other there; no path nests one save inside the other —
/// the Settings commit runs its steps sequentially), not on
/// the file itself (the atomic replace swaps its inode on
/// every commit, so a flock on the old inode excludes nobody
/// who opens the new one) and not on a sibling lockfile
/// (nothing is left behind in the config directory, and there
/// is no lock path to swap for a FIFO or symlink). A symlinked
/// config directory still contends correctly — the flock is on
/// the resolved directory inode, re-checked after locking so a
/// directory replaced between open and flock is retried rather
/// than locking an orphaned inode. Closing the fd releases the
/// lock, so a crash mid-commit cannot leave a stale lock.
///
/// Windows cannot open a directory through `std`, so there the
/// lock sits on a sibling `<file>.lock` file
/// (`launcher.json.lock` / `launcher_settings.json.lock` — the
/// two stores do not exclude each other there, which is fine:
/// they touch different files), created empty and never
/// deleted (unlinking it under a holder would let a third
/// process create and lock a fresh inode while a waiter still
/// holds the unlinked one). A pre-existing symlink or non-file
/// at that path is refused rather than followed, and the
/// opened handle must still be a regular file.
///
/// Only this app's processes take the lock — sync tools and
/// hand edits do not, so their writes are still guarded only
/// by the three-way merge and the atomic replace; the
/// read-to-rename gap remains open to them. The registry
/// exports that mirror a save run inside the lock on the
/// merged document (see `save_to_with_export`), so this app's
/// own copies cannot interleave a newer write+export with an
/// older export. Never fails: if the lock cannot be
/// taken — parent missing or not a directory, a filesystem
/// without `flock`, or the holder outlasting `timeout` — the
/// caller logs and proceeds unlocked at the pre-lock race
/// exposure rather than not saving at all. The wait is bounded
/// polling, so a wedged holder delays a save by at most
/// `timeout`.
pub(crate) fn acquire_launcher_store_lock(path: &Path, timeout: Duration) -> Option<fs::File> {
    let deadline = Instant::now() + timeout;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        // Bounded retries for the directory being replaced under
        // us (below); contention waits on the deadline instead.
        for _ in 0..4 {
            let dir = fs::File::open(parent).ok()?;
            if !dir.metadata().ok()?.is_dir() {
                return None;
            }
            if !try_lock_bounded(&dir, deadline) {
                return None;
            }
            // The flock must sit on the directory `parent` still
            // names: if it was unlinked and recreated between
            // open and flock (config cleaner, sync tool), this
            // lock is on an orphaned inode the next process will
            // not contend on. Drop it and retry on the current
            // one.
            let current = fs::metadata(parent).ok()?;
            let locked = dir.metadata().ok()?;
            if locked.dev() == current.dev() && locked.ino() == current.ino() {
                return Some(dir);
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let mut lock_name = path.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        match fs::symlink_metadata(&lock_path) {
            Ok(md) if md.file_type().is_symlink() || !md.is_file() => return None,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        try_lock_bounded(&file, deadline).then_some(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, deadline);
        None
    }
}

/// Poll `file`'s exclusive advisory lock until it is taken or
/// `deadline` passes. `false` means proceed unlocked: either
/// the holder outlasted the bound or the filesystem refused
/// the lock outright.
#[cfg(any(unix, windows))]
fn try_lock_bounded(file: &fs::File, deadline: Instant) -> bool {
    loop {
        match file.try_lock() {
            Ok(()) => return true,
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(fs::TryLockError::Error(_)) => return false,
        }
    }
}

/// Total time one launcher startup batch may spend probing stored
/// paths (relative-path migration, autostart-target existence)
/// before treating the rest as unknown. Local probes are
/// sub-millisecond and a healthy LAN share answers in a few round
/// trips, so this never bites in normal use; it exists for the
/// stored spelling that resolves through a dead network share (a
/// symlinked folder onto a hard-mounted export, a stale UNC
/// target), where a synchronous `is_file`/`exists` on the startup
/// path blocks for the filesystem's own timeout — tens of seconds
/// on SMB, potentially unbounded on NFS. Same budget as the
/// engine's Recent canonicalisation bound.
const LAUNCHER_PATH_PROBE_BUDGET: Duration = Duration::from_millis(500);

/// How long a spelling whose probe timed out is skipped (reported
/// unknown without probing) before it is tried again. Without
/// this, every load would pay the full budget again while the dead
/// entry sits in the store, and each attempt would leave another
/// worker thread parked inside the filesystem call.
const LAUNCHER_PATH_PROBE_SKIP_TTL: Duration = Duration::from_secs(300);

/// Spellings whose probe timed out, mapped to when they may be
/// probed again. Process-wide, so the migration batch and the
/// autostart heal share it.
static LAUNCHER_PATH_PROBE_TIMED_OUT: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);

enum PathProbeMsg {
    Started(usize),
    Done(usize, bool),
}

/// Probe `paths` with `probe` within the startup budget: `Some`
/// is the probe's answer, `None` means unknown (timed out, still
/// in its skip window, queued behind a timed-out probe, or the
/// worker could not spawn). Unknown is NEVER a synonym for
/// missing — callers must keep the entry / registration exactly
/// as stored and let a later launch retry.
pub(crate) fn probe_paths_bounded<F>(paths: &[PathBuf], probe: F) -> Vec<Option<bool>>
where
    F: Fn(&Path) -> bool + Send + 'static,
{
    probe_paths_bounded_with(
        paths,
        LAUNCHER_PATH_PROBE_BUDGET,
        &LAUNCHER_PATH_PROBE_TIMED_OUT,
        probe,
    )
}

/// [`probe_paths_bounded`] with the budget, timed-out registry and
/// probe injected, so the slow-filesystem behaviour is testable
/// without a real dead share.
///
/// Probing runs on ONE worker thread for the whole batch (never
/// one thread per path — a pathological store holds up to
/// [`MAX_LAUNCHER_ENTRIES`] relative spellings) and answers stream
/// back as they land: paths answered before the budget expires
/// keep their answer, the path still in flight at expiry and any
/// not yet attempted report unknown. Only the in-flight spelling
/// is recorded as timed out — the ones behind it were never
/// probed and must not be poisoned; the next batch probes them
/// with the dead one skipped. Identical spellings probe once.
/// The worker is detached, never joined: if the filesystem call
/// eventually returns it observes the cancellation flag (or the
/// closed channel) and exits, so a hung share parks at most one
/// thread per distinct dead spelling per skip-TTL window instead
/// of hanging startup. A zero budget (or a failed thread spawn)
/// reports everything unknown without probing.
fn probe_paths_bounded_with<F>(
    paths: &[PathBuf],
    budget: Duration,
    timed_out: &Mutex<Option<HashMap<PathBuf, Instant>>>,
    probe: F,
) -> Vec<Option<bool>>
where
    F: Fn(&Path) -> bool + Send + 'static,
{
    let mut answers: Vec<Option<bool>> = vec![None; paths.len()];
    if budget.is_zero() || paths.is_empty() {
        return answers;
    }
    // Distinct spellings worth probing, each with every index it
    // answers. Spellings still inside their skip window stay
    // unknown.
    let now = Instant::now();
    let mut work: Vec<(PathBuf, Vec<usize>)> = Vec::new();
    let mut work_pos: HashMap<&Path, usize> = HashMap::new();
    {
        let mut registry = timed_out.lock().unwrap_or_else(|e| e.into_inner());
        let registry = registry.get_or_insert_with(HashMap::new);
        registry.retain(|_, retry_at| *retry_at > now);
        for (idx, path) in paths.iter().enumerate() {
            if registry.contains_key(path.as_path()) {
                continue;
            }
            match work_pos.get(path.as_path()) {
                Some(&pos) => work[pos].1.push(idx),
                None => {
                    work_pos.insert(path.as_path(), work.len());
                    work.push((path.clone(), vec![idx]));
                }
            }
        }
    }
    if work.is_empty() {
        return answers;
    }
    let work = Arc::new(work);
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<PathProbeMsg>();
    let worker_work = Arc::clone(&work);
    let worker_cancelled = Arc::clone(&cancelled);
    let spawned = std::thread::Builder::new()
        .name("launcher-path-probe".to_string())
        .spawn(move || {
            for (pos, (path, _)) in worker_work.iter().enumerate() {
                if worker_cancelled.load(Ordering::Relaxed) {
                    break;
                }
                if tx.send(PathProbeMsg::Started(pos)).is_err() {
                    break;
                }
                let answer = probe(path);
                if tx.send(PathProbeMsg::Done(pos, answer)).is_err() {
                    break;
                }
            }
        });
    if spawned.is_err() {
        return answers;
    }
    let deadline = Instant::now() + budget;
    let mut in_flight: Option<usize> = None;
    let mut done = 0usize;
    let mut budget_expired = false;
    while done < work.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            budget_expired = true;
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(PathProbeMsg::Started(pos)) => in_flight = Some(pos),
            Ok(PathProbeMsg::Done(pos, answer)) => {
                in_flight = None;
                done += 1;
                for &idx in &work[pos].1 {
                    answers[idx] = Some(answer);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                budget_expired = true;
                break;
            }
            // Worker died (a panicking probe): whatever already
            // landed stands, the rest stays unknown.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if budget_expired {
        // Only the spelling actually inside the filesystem call
        // is known-slow; record just that one. (Also covers the
        // Started-arrived-just-as-the-budget-ran-out edge, where
        // no recv ever times out.)
        if let Some(pos) = in_flight {
            let mut registry = timed_out.lock().unwrap_or_else(|e| e.into_inner());
            registry.get_or_insert_with(HashMap::new).insert(
                work[pos].0.clone(),
                Instant::now() + LAUNCHER_PATH_PROBE_SKIP_TTL,
            );
        }
    }
    cancelled.store(true, Ordering::Relaxed);
    answers
}

/// Pin pre-existing relative entry paths to the cwd that can
/// resolve them right now. Entries persisted before commit-time
/// absolutizing (or hand-edited / imported) replay against whatever
/// cwd the next launcher process starts in, so a relative spelling
/// silently fails the replay file-exists gate — or resolves to a
/// same-named file elsewhere. Only a relative path that is a real
/// file under THIS cwd is absolutized (lexically, same spelling);
/// unresolvable relative, absolute, URL and empty spellings keep
/// their exact form — no guessing, no deletion. Load does not
/// rewrite the store; the pinned spelling persists through the
/// existing save-on-close.
///
/// The `is_file` probes run as ONE bounded batch
/// ([`probe_paths_bounded`]): this is the startup path, the store
/// may hold thousands of relative spellings, and one resolving
/// through a dead share must not hang the launch — nor be treated
/// as missing. A timed-out / unattempted spelling keeps its exact
/// relative form (the entry, its selection and ghost semantics
/// untouched) and is retried on a later load once its skip window
/// passes; entries answered before the budget expires still pin.
fn migrate_entry_paths(entries: &mut [HotkeyEntry]) {
    migrate_entry_paths_with(
        entries,
        LAUNCHER_PATH_PROBE_BUDGET,
        &LAUNCHER_PATH_PROBE_TIMED_OUT,
        // A trailing-separator spelling of a file under this cwd
        // resolves here just like its plain spelling (replay
        // heals it read-side), so pin it too instead of leaving
        // it cwd-dependent.
        |path| path.is_file() || heal_trailing_separator_path(path).is_file(),
    );
}

/// [`migrate_entry_paths`] with the budget, registry and probe
/// injected for tests.
fn migrate_entry_paths_with<F>(
    entries: &mut [HotkeyEntry],
    budget: Duration,
    timed_out: &Mutex<Option<HashMap<PathBuf, Instant>>>,
    is_file: F,
) where
    F: Fn(&Path) -> bool + Send + 'static,
{
    let candidates: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.path.as_os_str().is_empty() && !e.path.is_absolute())
        .map(|(idx, _)| idx)
        .collect();
    if candidates.is_empty() {
        return;
    }
    let paths: Vec<PathBuf> = candidates
        .iter()
        .map(|&idx| entries[idx].path.clone())
        .collect();
    let answers = probe_paths_bounded_with(&paths, budget, timed_out, is_file);
    for (&idx, answer) in candidates.iter().zip(answers) {
        if answer == Some(true) {
            // Verbatim even when the cwd (or the name itself) is
            // non-UTF-8: the pinned spelling must name the same
            // file.
            if let Ok(absolute) = std::path::absolute(&entries[idx].path) {
                entries[idx].path = absolute;
            }
        }
        // Some(false) (genuinely not a file here) and None
        // (unknown — slow share, skipped, unattempted) both keep
        // the exact stored spelling.
    }
}

/// Per-element tolerant `launcher.json` parse (open-recorder-rs-53i).
/// The previous whole-document `serde_json::from_str::<LauncherStore>`
/// let ONE malformed `Hotkeys[]` entry — or a wrong-typed
/// `StartLauncherMinimized` — reset the ENTIRE store via
/// `unwrap_or_default()`, wiping every binding. The C# specified reads
/// each `Hotkey{n}*` registry value independently, so one bad value
/// never affects its siblings; mirror that blast radius here:
///   * top level must be a JSON object, else pure defaults (same as the
///     old corrupt-file fallback);
///   * `Hotkeys` must be an array — each ELEMENT is parsed
///     field-by-field ([`parse_entry_lenient`]): a wrong-typed field
///     falls back to its own default and only a non-object element
///     is dropped, so one garbage field no longer deletes the whole
///     binding (path included) on the next save-on-close;
///   * `StartLauncherMinimized` survives a damaged `Hotkeys` array and
///     vice versa;
///   * a case-variant spelling of a known key (`hotkeys`) loads as
///     that key, like settings.json — the exact canonical spelling
///     is authoritative over a variant shadow, and among variants
///     the last spelling wins, like duplicate keys;
///   * unknown top-level keys are not carried in memory: the save
///     merges them verbatim from the document currently on disk
///     ([`merge_foreign_top_keys`]), so a foreign writer's key
///     added after load survives and one it deleted stays deleted.
fn parse_store_lenient(text: &str) -> LauncherStore {
    let Some(serde_json::Value::Object(map)) = openrecorder_engine::parse_store_value(text) else {
        return LauncherStore::default();
    };
    // Resolve exact-vs-variant per known key before applying
    // either, so a variant never overwrites the exact value
    // regardless of document order.
    let mut hotkeys: Option<serde_json::Value> = None;
    let mut hotkeys_variant: Option<serde_json::Value> = None;
    let mut minimized: Option<serde_json::Value> = None;
    let mut minimized_variant: Option<serde_json::Value> = None;
    // Recognized padded spellings load as the canonical key;
    // ambiguous ones stay foreign for the save merge.
    let padded = openrecorder_engine::settings_store::unambiguous_padded_keys(
        map.keys().map(String::as_str),
        &["Hotkeys", "StartLauncherMinimized"],
    );
    for (key, value) in map {
        match padded.get(&key).map_or(key.as_str(), String::as_str) {
            "Hotkeys" => hotkeys = Some(value),
            "StartLauncherMinimized" => minimized = Some(value),
            _ if key.eq_ignore_ascii_case("Hotkeys") => hotkeys_variant = Some(value),
            _ if key.eq_ignore_ascii_case("StartLauncherMinimized") => {
                minimized_variant = Some(value)
            }
            _ => {}
        }
    }
    let mut store = LauncherStore::default();
    if let Some(value) = minimized.or(minimized_variant) {
        if let Some(b) = coerce_bool(&value) {
            store.start_minimized = b;
        }
    }
    if let Some(serde_json::Value::Array(arr)) = hotkeys.or(hotkeys_variant) {
        // Stop once the cap is full (one extra probe tells
        // truncation from an exactly-at-cap list): parsing
        // every element of a pathological file — and then
        // registering/cloning all of them — is the startup
        // hang MAX_LAUNCHER_ENTRIES exists to prevent.
        // A non-array `Hotkeys` keeps the field default (empty
        // list), same as serde's per-field `#[serde(default)]`.
        let mut entries: Vec<HotkeyEntry> = arr
            .into_iter()
            .filter_map(parse_entry_lenient)
            // Mask garbage modifier bits (only Alt|Control|
            // Shift|Win exist), drop garbage VKs to unbound
            // and heal NUL-bearing paths to empty, so chord
            // equality/display match what registration arms
            // and no unreplayable garbage row survives load.
            .map(|mut e| {
                e.vk = sanitize_hotkey_vk(e.vk);
                e.modifier &= 0xF;
                sanitize_entry_path(&mut e.path);
                e
            })
            .take(MAX_LAUNCHER_ENTRIES + 1)
            .collect();
        if entries.len() > MAX_LAUNCHER_ENTRIES {
            entries.truncate(MAX_LAUNCHER_ENTRIES);
            openrecorder_engine::err_line!(
                "warning: launcher.json hotkeys truncated to \
                 {MAX_LAUNCHER_ENTRIES} entries"
            );
        }
        // One bounded batch for every retained relative
        // spelling (never the truncated overflow): a
        // dead-share entry cannot hang startup, and an
        // unknown answer keeps the spelling verbatim.
        migrate_entry_paths(&mut entries);
        store.entries = entries;
    }
    store
}

/// The parts of a decimal-string spelling (`" 88 "`, `"-1.0"`):
/// sign, integer digits, fraction digits (empty when absent).
/// Only that grammar counts — no exponent, hex, or unit suffix
/// a hand editor might mean something else by. Mirrors the
/// engine settings store's helper, whose lossy predicate judges
/// this load.
fn decimal_string_parts(text: &str) -> Option<(bool, &str, &str)> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (int_digits, frac_digits) = match digits.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (digits, ""),
    };
    if int_digits.is_empty()
        || !int_digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.contains('.')
            && (frac_digits.is_empty() || !frac_digits.bytes().all(|b| b.is_ascii_digit())))
    {
        return None;
    }
    Some((negative, int_digits, frac_digits))
}

/// The integer a decimal string denotes, clamped to the `i32`
/// bound like an oversize JSON number, so the load's own range
/// rule (VK drop-to-unbound, modifier mask) applies instead of
/// the field default. `None` for a non-integral or non-decimal
/// spelling.
fn decimal_string_i32(text: &str) -> Option<i32> {
    let (negative, int_digits, frac_digits) = decimal_string_parts(text)?;
    if !frac_digits.bytes().all(|b| b == b'0') {
        return None;
    }
    let significant = int_digits.trim_start_matches('0');
    if significant.len() > 10 {
        return Some(if negative { i32::MIN } else { i32::MAX });
    }
    let magnitude: i64 = if significant.is_empty() {
        0
    } else {
        significant.parse().ok()?
    };
    let value = if negative { -magnitude } else { magnitude };
    Some(value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
}

/// Unambiguous integer coercion for a hand-edited store field: a
/// JSON integer, an integral JSON float (`88.0` — what some
/// editors/sync tools emit), or a decimal string (`"88"`,
/// `"88.0"`), clamped to the `i32` bound when oversize.
/// Anything else is garbage and yields `None` (the field
/// default applies).
fn coerce_i32(value: &serde_json::Value) -> Option<i32> {
    if let Some(n) = value.as_i64() {
        return Some(n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
    }
    if let Some(n) = value.as_u64() {
        return Some(n.min(i32::MAX as u64) as i32);
    }
    if let Some(f) = value.as_f64() {
        return (f.is_finite() && f.fract() == 0.0)
            .then_some(f.clamp(i32::MIN as f64, i32::MAX as f64) as i32);
    }
    decimal_string_i32(value.as_str()?)
}

/// Unambiguous boolean coercion: a JSON bool, a
/// registry-DWORD-style integer (`0`/`1` — `Hotkey{n}enabled` is
/// a DWORD in the specified store, so hand-edits copy that
/// spelling; dropping it to the `enabled: true` default would
/// silently ARM a disabled hotkey), an integral float
/// (`0.0`), or a `"true"`/`"false"`/integer/word string (the
/// word spellings — `"no"`/`"off"`/`"disabled"` and their
/// opposites — the settings store loads, shared via
/// `settings_store::word_bool`). Shared with the
/// launcher-settings `AutoStart` load, whose store accepts
/// the same spellings as every sibling boolean.
pub(crate) fn coerce_bool(value: &serde_json::Value) -> Option<bool> {
    if let Some(b) = value.as_bool() {
        return Some(b);
    }
    if let Some(n) = value.as_i64() {
        return Some(n != 0);
    }
    if let Some(n) = value.as_u64() {
        return Some(n != 0);
    }
    if let Some(f) = value.as_f64() {
        return (f.is_finite() && f.fract() == 0.0).then_some(f != 0.0);
    }
    match value.as_str()?.trim() {
        s if s.eq_ignore_ascii_case("true") => Some(true),
        s if s.eq_ignore_ascii_case("false") => Some(false),
        s => openrecorder_engine::settings_store::word_bool(s)
            .or_else(|| decimal_string_i32(s).map(|n| n != 0)),
    }
}

/// One `Hotkeys[]` element, field-by-field: each known field is
/// coerced independently and a garbage field falls back to its
/// `HotkeyEntry::default` value while its siblings survive — the
/// registry reads `Hotkey{n}key/modifier/path/enabled` as four
/// independent values, so one bad value never took the other three
/// with it. Only a non-object element (no fields to salvage) is
/// dropped. A case-variant spelling of a known field (`enabled`)
/// loads as that field — ignoring it would silently ARM a hotkey
/// the user disabled — with the exact spelling authoritative over
/// a variant shadow and the last variant winning among variants,
/// like settings.json. Genuinely unknown fields ride along
/// verbatim in [`HotkeyEntry::extra`].
fn parse_entry_lenient(value: serde_json::Value) -> Option<HotkeyEntry> {
    let serde_json::Value::Object(map) = value else {
        return None;
    };
    const FIELDS: [&str; 4] = ["Key", "Modifier", "Path", "Enabled"];
    let mut entry = HotkeyEntry::default();
    // Variant spellings are applied only where the exact field is
    // absent, so collect them first (last variant wins).
    let mut variants: Vec<(&str, &serde_json::Value)> = Vec::new();
    // Recognized padded spellings (`" Enabled "`) load as the
    // field — ignoring one would ARM a disabled hotkey;
    // ambiguous padded spellings stay in `extra` verbatim.
    let padded = openrecorder_engine::settings_store::unambiguous_padded_keys(
        map.keys().map(String::as_str),
        &FIELDS,
    );
    for (key, value) in &map {
        if let Some(canonical) = padded.get(key) {
            let known = FIELDS
                .iter()
                .find(|known| **known == canonical.as_str())
                .copied()
                .unwrap_or("Enabled");
            apply_entry_field(&mut entry, known, value);
            continue;
        }
        match FIELDS.iter().find(|known| key.eq_ignore_ascii_case(known)) {
            Some(known) if *known == key.as_str() => apply_entry_field(&mut entry, known, value),
            Some(known) => variants.push((known, value)),
            None => {
                entry.extra.insert(key.clone(), value.clone());
            }
        }
    }
    for (known, value) in variants {
        if !map.contains_key(known) {
            apply_entry_field(&mut entry, known, value);
        }
    }
    Some(entry)
}

/// Apply one known entry field's stored value, coercing the
/// unambiguous spellings and leaving the field default on garbage.
fn apply_entry_field(entry: &mut HotkeyEntry, field: &str, value: &serde_json::Value) {
    match field {
        "Key" => {
            // A key-name spelling (`"F9"`, `"enter"`) is what
            // the chord label shows; dropping it to the 0
            // default would silently unbind the entry. The
            // numeric coercion runs first, so `"5"` stays VK 5.
            if let Some(vk) = coerce_i32(value).or_else(|| {
                value
                    .as_str()
                    .and_then(openrecorder_engine::settings_store::hotkey_key_from_name)
            }) {
                entry.vk = vk;
            }
        }
        "Modifier" => {
            // A modifier-name spelling (`"Ctrl"`, `"ctrl+alt"`)
            // is what the chord label shows; dropping it to the
            // 0 default would arm the bare key with no modifier.
            if let Some(mods) = coerce_i32(value).or_else(|| {
                value
                    .as_str()
                    .and_then(openrecorder_engine::settings_store::hotkey_modifiers_from_name)
            }) {
                entry.modifier = mods;
            }
        }
        "Path" => {
            if let Some(path) = entry_path_from_json(value) {
                entry.path = path;
            }
        }
        "Enabled" => {
            if let Some(enabled) = coerce_bool(value) {
                entry.enabled = enabled;
            }
        }
        _ => {}
    }
}

/// Merge the genuinely foreign top-level keys of the document
/// currently at `path` into the pretty-printed save payload
/// `json`, verbatim — the launcher stores' analogue of the
/// settings per-key merge's foreign-key preservation. Keys that
/// are a known key or a case-variant spelling of one are NOT
/// merged: the payload already carries the canonical key, and a
/// variant left behind would be a stale shadow (the original is
/// `.bak`-preserved by the lossy check). Reading the current
/// document at save time means a foreign key added after load
/// survives and one deleted after load stays deleted. A missing
/// or unparseable document merges nothing (the preserve step has
/// already dealt with a corrupt original). The payload's own key
/// order is kept; foreign keys are spliced in before the closing
/// brace.
pub(crate) fn merge_foreign_top_keys(path: &Path, known: &[&str], json: String) -> String {
    let Ok(text) = openrecorder_engine::read_store_text(path) else {
        return json;
    };
    let Some(serde_json::Value::Object(map)) = openrecorder_engine::parse_store_value(&text) else {
        return json;
    };
    // Recognized padded spellings heal into the payload's
    // canonical key and are not merged back; ambiguous padded
    // spellings are foreign and ride along verbatim.
    let padded = openrecorder_engine::settings_store::unambiguous_padded_keys(
        map.keys().map(String::as_str),
        known,
    );
    let foreign: serde_json::Map<String, serde_json::Value> = map
        .into_iter()
        .filter(|(key, _)| {
            !padded.contains_key(key)
                && !known
                    .iter()
                    .any(|known_key| key.eq_ignore_ascii_case(known_key))
        })
        .collect();
    if foreign.is_empty() {
        return json;
    }
    let Ok(pretty) = serde_json::to_string_pretty(&serde_json::Value::Object(foreign)) else {
        return json;
    };
    // `pretty` is `{\n  "K": v, ...\n}`; splice its members into
    // the payload object, which always carries at least one known
    // key, so a separating comma is always correct.
    let Some(members) = pretty
        .strip_prefix("{\n")
        .and_then(|rest| rest.strip_suffix("\n}"))
    else {
        return json;
    };
    let Some(body) = json.strip_suffix('}') else {
        return json;
    };
    format!("{},\n{members}\n}}", body.trim_end())
}

// ---------------- foreign-edit merge (known keys / entries) ----------------
//
// The launcher stores were the siblings still saving whole-store:
// unknown top-level keys already merged from disk, but a known-key
// or entry edit another writer made after our load (hand edit, a
// second copy, a sync tool) lost to the next save-on-close even
// when this session never touched that part. The settings store
// solved this with a per-path load snapshot and a per-key merge;
// here the same snapshot idea drives a three-way merge: parts this
// session changed since the snapshot win, parts it did not take
// the document currently on disk. An entry this session deleted
// stays deleted even if a foreign writer edited it after load,
// and an entry both sides edited merges field by field. With no
// snapshot (this process never loaded the file — first-run save,
// registry import) the store writes whole, preserving foreign
// top-level keys, exactly as before.

static LAUNCHER_SNAPSHOTS: Mutex<Option<HashMap<PathBuf, LauncherStore>>> = Mutex::new(None);
static LAUNCHER_SETTINGS_SNAPSHOTS: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);

fn launcher_snapshots() -> std::sync::MutexGuard<'static, Option<HashMap<PathBuf, LauncherStore>>> {
    LAUNCHER_SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn launcher_settings_snapshots() -> std::sync::MutexGuard<'static, Option<HashMap<PathBuf, bool>>> {
    LAUNCHER_SETTINGS_SNAPSHOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Stable snapshot identity for a store path, independent of
/// whether the file exists yet: canonicalize only the parent
/// chain (nearest existing ancestor, missing tail appended
/// lexically) and append the file name verbatim, so a first-run
/// load (file absent) and the later save share one key even
/// through a symlinked config dir. Same rule as the settings
/// store's snapshot key.
fn launcher_snapshot_key(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return path.to_path_buf(),
        }
    };
    let Some(file_name) = absolute.file_name().map(|n| n.to_os_string()) else {
        return absolute;
    };
    let parent = absolute.parent().unwrap_or_else(|| Path::new(""));
    let mut ancestor = parent;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut key = loop {
        match fs::canonicalize(ancestor) {
            Ok(canon) => break canon,
            Err(_) => match (ancestor.parent(), ancestor.file_name()) {
                (Some(up), Some(name)) => {
                    tail.push(name.to_os_string());
                    ancestor = up;
                }
                _ => break parent.to_path_buf(),
            },
        }
    };
    for component in tail.iter().rev() {
        if component == ".." {
            key.pop();
        } else if component != "." {
            key.push(component);
        }
    }
    key.push(file_name);
    key
}

fn record_launcher_snapshot(path: &Path, store: &LauncherStore) {
    launcher_snapshots()
        .get_or_insert_with(HashMap::new)
        .insert(launcher_snapshot_key(path), store.clone());
}

fn clear_launcher_snapshot(path: &Path) {
    if let Some(map) = launcher_snapshots().as_mut() {
        map.remove(&launcher_snapshot_key(path));
    }
}

/// Merge base for `launcher_settings.json` (`AutoStart`), recorded
/// by `launcher_dialogs` on load and after each save.
pub(crate) fn launcher_settings_snapshot(path: &Path) -> Option<bool> {
    launcher_settings_snapshots()
        .as_ref()
        .and_then(|map| map.get(&launcher_snapshot_key(path)).copied())
}

pub(crate) fn record_launcher_settings_snapshot(path: &Path, auto_start: bool) {
    launcher_settings_snapshots()
        .get_or_insert_with(HashMap::new)
        .insert(launcher_snapshot_key(path), auto_start);
}

/// Persisted-entry equality: `registered` is runtime state, never
/// persisted, so it must not count as a session change.
fn entry_eq(a: &HotkeyEntry, b: &HotkeyEntry) -> bool {
    a.vk == b.vk
        && a.modifier == b.modifier
        && a.path == b.path
        && a.enabled == b.enabled
        && a.extra == b.extra
}

fn store_eq(a: &LauncherStore, b: &LauncherStore) -> bool {
    a.start_minimized == b.start_minimized
        && a.entries.len() == b.entries.len()
        && a.entries
            .iter()
            .zip(&b.entries)
            .all(|(x, y)| entry_eq(x, y))
}

/// The store to write for `ours` at `path`: `ours` merged three
/// ways against the load snapshot and the document currently on
/// disk (see the section comment). A disk document that is
/// missing counts as the empty default store (a foreign deletion
/// is a reset this session must not resurrect from its stale
/// copy); a corrupt/non-object document falls back to `ours`
/// whole — the preserve step has already `.bak`-guarded its
/// bytes, exactly as the pre-merge save did.
fn merge_launcher_store(path: &Path, ours: &LauncherStore) -> LauncherStore {
    let base = launcher_snapshots()
        .as_ref()
        .and_then(|map| map.get(&launcher_snapshot_key(path)).cloned());
    let Some(base) = base else {
        return ours.clone();
    };
    let disk = match openrecorder_engine::read_store_text(path) {
        Ok(text) => match openrecorder_engine::parse_store_value(&text) {
            Some(serde_json::Value::Object(_)) => parse_store_lenient(&text),
            _ => return ours.clone(),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => LauncherStore::default(),
        Err(_) => return ours.clone(),
    };
    if store_eq(&disk, &base) {
        // Nobody else wrote since the base: write our store
        // verbatim (order and duplicates included), which also
        // heals case-variant/coerced/garbage spellings and the
        // relative-path migration exactly as the old save did.
        return ours.clone();
    }
    LauncherStore {
        entries: merge_entries(&base.entries, &ours.entries, &disk.entries),
        start_minimized: if ours.start_minimized == base.start_minimized {
            disk.start_minimized
        } else {
            ours.start_minimized
        },
    }
}

/// What one side did to a base entry.
enum EntryDisposition {
    Unchanged,
    Deleted,
    Edited(HotkeyEntry),
}

/// One side's delta against the base list: a disposition per base
/// entry plus insertions anchored after each base entry
/// (`insertions[0]` leads the list, `insertions[i + 1]` follows
/// base entry `i`).
struct EntryDelta {
    dispositions: Vec<EntryDisposition>,
    insertions: Vec<Vec<HotkeyEntry>>,
}

/// Align `other` against `base` by exact-entry LCS: matched
/// entries are unchanged, and each gap between matches pairs its
/// base/other entries as edits — by field similarity, not raw
/// position, so a deletion next to an edit still pairs the edit
/// with the entry it came from — with excess base entries as
/// deletions and excess other entries as insertions. Entries
/// carry no stable id, so exact content is the identity — a
/// moved entry reads as delete+insert, which still merges
/// correctly unless the other side edited that same entry (the
/// moved copy then wins; a deliberate reorder is a session
/// change). Pathological lists fall back to index pairing so the
/// quadratic table stays bounded.
fn entry_delta(base: &[HotkeyEntry], other: &[HotkeyEntry]) -> EntryDelta {
    let mut dispositions: Vec<EntryDisposition> =
        (0..base.len()).map(|_| EntryDisposition::Deleted).collect();
    let mut insertions: Vec<Vec<HotkeyEntry>> = vec![Vec::new(); base.len() + 1];
    let matches = entry_matches(base, other);
    let mut prev_base: Option<usize> = None;
    let mut prev_other: Option<usize> = None;
    for pair in matches.into_iter().map(Some).chain(std::iter::once(None)) {
        let (base_idx, other_idx) = match pair {
            Some((b, o)) => (Some(b), Some(o)),
            None => (None, None),
        };
        let base_gap_start = prev_base.map_or(0, |i| i + 1);
        let other_gap_start = prev_other.map_or(0, |i| i + 1);
        let base_gap_end = base_idx.unwrap_or(base.len());
        let other_gap_end = other_idx.unwrap_or(other.len());
        let pairs = pair_gap(
            &base[base_gap_start..base_gap_end],
            &other[other_gap_start..other_gap_end],
        );
        let mut paired_other = vec![false; other_gap_end - other_gap_start];
        for (base_rel, other_rel) in pairs {
            dispositions[base_gap_start + base_rel] =
                EntryDisposition::Edited(other[other_gap_start + other_rel].clone());
            paired_other[other_rel] = true;
        }
        // Unpaired base entries stay Deleted; unpaired other
        // entries are insertions anchored after the previous
        // match.
        let anchor = prev_base.map_or(0, |i| i + 1);
        for (rel, entry) in other[other_gap_start..other_gap_end].iter().enumerate() {
            if !paired_other[rel] {
                insertions[anchor].push(entry.clone());
            }
        }
        if let (Some(b), Some(o)) = (base_idx, other_idx) {
            dispositions[b] = EntryDisposition::Unchanged;
            prev_base = Some(b);
            prev_other = Some(o);
        }
    }
    EntryDelta {
        dispositions,
        insertions,
    }
}

/// How alike two entries are, for pairing edits inside a gap:
/// the chord and path identify an entry most, so they weigh
/// double. An edit that changed every field scores 0 and still
/// pairs when nothing better competes (see [`pair_gap`]).
fn entry_similarity(a: &HotkeyEntry, b: &HotkeyEntry) -> u32 {
    (a.vk == b.vk) as u32 * 2
        + (a.path == b.path) as u32 * 2
        + (a.modifier == b.modifier) as u32
        + (a.enabled == b.enabled) as u32
        + (a.extra == b.extra) as u32
}

/// Pair a gap's base/other entries as edits: as many pairs as
/// possible, choosing the assignment with the highest total
/// field similarity (order-preserving). Unpaired base entries
/// are deletions, unpaired other entries insertions. Gaps are
/// the changed runs between exact matches, so they stay small;
/// a pathological gap pairs in order instead of building a
/// quadratic table.
fn pair_gap(base_gap: &[HotkeyEntry], other_gap: &[HotkeyEntry]) -> Vec<(usize, usize)> {
    const MAX_GAP_CELLS: usize = 1 << 20;
    if base_gap.len().saturating_mul(other_gap.len()) > MAX_GAP_CELLS {
        return (0..base_gap.len().min(other_gap.len()))
            .map(|i| (i, i))
            .collect();
    }
    // score[i][j] = best (pairs, similarity) for the suffixes
    // base_gap[i..] / other_gap[j..], packed pairs-major.
    let mut score = vec![vec![0u32; other_gap.len() + 1]; base_gap.len() + 1];
    for i in (0..base_gap.len()).rev() {
        for j in (0..other_gap.len()).rev() {
            let pair = score[i + 1][j + 1] + 100 + entry_similarity(&base_gap[i], &other_gap[j]);
            score[i][j] = pair.max(score[i + 1][j]).max(score[i][j + 1]);
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < base_gap.len() && j < other_gap.len() {
        let pair = score[i + 1][j + 1] + 100 + entry_similarity(&base_gap[i], &other_gap[j]);
        if score[i][j] == pair {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if score[i][j] == score[i + 1][j] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// Matched `(base, other)` index pairs: exact-entry LCS, or index
/// pairing when the table would be pathological.
fn entry_matches(base: &[HotkeyEntry], other: &[HotkeyEntry]) -> Vec<(usize, usize)> {
    const MAX_LCS_CELLS: usize = 1 << 20;
    if base.len().saturating_mul(other.len()) > MAX_LCS_CELLS {
        return (0..base.len().min(other.len()))
            .filter(|&i| entry_eq(&base[i], &other[i]))
            .map(|i| (i, i))
            .collect();
    }
    // lengths[i][j] = LCS length of base[i..] and other[j..].
    let mut lengths = vec![vec![0u32; other.len() + 1]; base.len() + 1];
    for i in (0..base.len()).rev() {
        for j in (0..other.len()).rev() {
            lengths[i][j] = if entry_eq(&base[i], &other[j]) {
                lengths[i + 1][j + 1] + 1
            } else {
                lengths[i + 1][j].max(lengths[i][j + 1])
            };
        }
    }
    let mut matches = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < base.len() && j < other.len() {
        if entry_eq(&base[i], &other[j]) {
            matches.push((i, j));
            i += 1;
            j += 1;
        } else if lengths[i + 1][j] >= lengths[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    matches
}

/// Field-by-field merge of an entry both sides edited: a field
/// this session left at its base value takes the foreign value,
/// a field it changed keeps ours. Unknown per-entry keys merge
/// the same way per key, so a foreign future field survives a
/// session toggle of the same entry.
fn merge_entry_fields(
    base: &HotkeyEntry,
    ours: &HotkeyEntry,
    foreign: &HotkeyEntry,
) -> HotkeyEntry {
    let mut extra = serde_json::Map::new();
    let keys: std::collections::BTreeSet<&String> = base
        .extra
        .keys()
        .chain(ours.extra.keys())
        .chain(foreign.extra.keys())
        .collect();
    for key in keys {
        let value = if ours.extra.get(key) == base.extra.get(key) {
            foreign.extra.get(key)
        } else {
            ours.extra.get(key)
        };
        if let Some(value) = value {
            extra.insert(key.clone(), value.clone());
        }
    }
    HotkeyEntry {
        vk: if ours.vk == base.vk {
            foreign.vk
        } else {
            ours.vk
        },
        modifier: if ours.modifier == base.modifier {
            foreign.modifier
        } else {
            ours.modifier
        },
        path: if ours.path == base.path {
            foreign.path.clone()
        } else {
            ours.path.clone()
        },
        enabled: if ours.enabled == base.enabled {
            foreign.enabled
        } else {
            ours.enabled
        },
        registered: ours.registered,
        extra,
    }
}

/// Three-way entry-list merge (see the section comment).
fn merge_entries(
    base: &[HotkeyEntry],
    ours: &[HotkeyEntry],
    disk: &[HotkeyEntry],
) -> Vec<HotkeyEntry> {
    let app = entry_delta(base, ours);
    let foreign = entry_delta(base, disk);
    let mut merged = Vec::new();
    // Insertions from both sides are kept, foreign first (disk
    // order), then this session's.
    let emit_insertions = |merged: &mut Vec<HotkeyEntry>, anchor: usize| {
        merged.extend(foreign.insertions[anchor].iter().cloned());
        merged.extend(app.insertions[anchor].iter().cloned());
    };
    emit_insertions(&mut merged, 0);
    for (i, base_entry) in base.iter().enumerate() {
        match (&app.dispositions[i], &foreign.dispositions[i]) {
            // A deliberate session deletion wins even over a
            // foreign edit of the same entry: the entry must not
            // be resurrected by the merge.
            (EntryDisposition::Deleted, _) => {}
            // A foreign deletion wins over an untouched entry; a
            // session edit of it is a deliberate change and wins.
            (EntryDisposition::Unchanged, EntryDisposition::Deleted) => {}
            (EntryDisposition::Edited(entry), EntryDisposition::Deleted) => {
                merged.push(entry.clone())
            }
            (EntryDisposition::Unchanged, EntryDisposition::Unchanged) => {
                merged.push(base_entry.clone())
            }
            (EntryDisposition::Edited(entry), EntryDisposition::Unchanged) => {
                merged.push(entry.clone())
            }
            (EntryDisposition::Unchanged, EntryDisposition::Edited(entry)) => {
                merged.push(entry.clone())
            }
            (EntryDisposition::Edited(ours_entry), EntryDisposition::Edited(foreign_entry)) => {
                merged.push(merge_entry_fields(base_entry, ours_entry, foreign_entry))
            }
        }
        emit_insertions(&mut merged, i + 1);
    }
    for entry in &mut merged {
        entry.vk = sanitize_hotkey_vk(entry.vk);
        entry.modifier &= 0xF;
        sanitize_entry_path(&mut entry.path);
    }
    merged
}

/// `MainForm_Load`/`MainForm_Shown`: `Settings.StartMinimized &&
/// !_noMinimize`. `_noMinimize` is `commandLineArgs[1] == "nominimize"`
/// in C# — i.e. the FIRST real argument here (argv[0] is the exe).
pub fn starts_minimized(store: &LauncherStore, args: &[String]) -> bool {
    store.start_minimized && !nominimize_arg(args)
}

/// Index of the first argument that is really the user's, skipping
/// leading arguments that are not: a macOS `-psn_…` process-serial
/// argument LaunchServices passes to bundled apps (rejecting it, or
/// letting it shadow a following `nominimize`, would break
/// Finder/`open --args` launches) and then the `--` end-of-options
/// separator. Each prefix is skipped at most once, in
/// LaunchServices order (the injected `-psn_…` comes first): a
/// second `--` or `-psn_…` is a positional the launcher does not
/// understand, so it must reach [`unknown_launcher_arg`] instead of
/// being silently swallowed on the way to `nominimize` — the same
/// rule the main binary's argument scan already applies.
fn launcher_arg_index(args: &[String]) -> usize {
    let mut i = 0;
    if args.get(i).is_some_and(|a| a.starts_with("-psn_")) {
        i += 1;
    }
    if args.get(i).is_some_and(|a| a == "--") {
        i += 1;
    }
    i
}

/// `args[1] == "nominimize"` (ordinal, case-sensitive — `==`), after
/// any leading `--`/`-psn_…` (see [`launcher_arg_index`]).
pub fn nominimize_arg(args: &[String]) -> bool {
    args.get(launcher_arg_index(args)).map(String::as_str) == Some("nominimize")
}

/// First argument the launcher does not understand, if any — a usage
/// error the caller must report (exit 1) instead of starting with
/// the argument silently dropped. The only meaningful argument is a
/// single `nominimize`; a typo (`nominimze`, `NoMinimize`,
/// `--nominimize`), any other flag/positional, a second argument, or
/// an empty argument used to be swallowed, so a mistyped launch
/// script started minimised (or forwarded ShowMe and exited 0) with
/// no sign anything was wrong. Leading `--`/`-psn_…` are skipped
/// (see [`launcher_arg_index`]); `-h`/`--help`/`-V`/`--version` are
/// only honoured as the very first argument by the caller, so they
/// are unknown anywhere else. A quoted-empty argument (`'""'` —
/// nested quoting copied from a script/task definition) is reported
/// as the empty argument it names, so the caller prints its
/// empty-argument line instead of naming an unknown argument `""`,
/// as the GUI/runner/compile/`--play` surfaces already do; only one
/// quote pair is the empty spelling, so `'""""'`, a lone quote, a
/// quoted path and a quoted `nominimize` stay verbatim.
pub fn unknown_launcher_arg(args: &[String]) -> Option<&str> {
    let start = launcher_arg_index(args);
    for (i, arg) in args.iter().enumerate().skip(start) {
        if i == start && arg == "nominimize" {
            continue;
        }
        if openrecorder_app::cli::strip_surrounding_quote_pair(std::ffi::OsStr::new(arg)).is_empty()
        {
            return Some("");
        }
        return Some(arg);
    }
    None
}

// ---------------- list model helpers (MainForm glue) ---------------------

/// Build the [`LauncherRow`] display model from entries — implementation of
/// `AddHotkeyToListView` (`item.Text = TextRepresentation`,
/// `SubItems.Add(Macropath)`, `Checked = IsEnabled`). `selected` starts
/// false and `playing` marks the row whose macro is currently replaying
/// (extension; C# has no such indicator). Test-only: the launcher
/// binary's `refresh_rows` builds the same model inline because it must
/// interleave ghost rows.
#[cfg(test)]
pub fn rows_from_entries(entries: &[HotkeyEntry], playing: Option<usize>) -> Vec<LauncherRow> {
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| LauncherRow {
            hotkey: e.hotkey_display().into(),
            macro_path: e.path_label().into(),
            enabled: e.enabled,
            selected: false,
            playing: Some(i) == playing,
        })
        .collect()
}

/// Case-insensitive comparison form for launcher sort/search text:
/// the shared type-ahead fold (full lowercase, so `İ` keeps its
/// `i` + combining-dot expansion; space separators fold to a plain
/// Space; canonical decomposition with mark ordering) with each
/// resulting char then simple-folded. Plain lowercasing alone
/// leaves the fold-only variant letters untouched — `ſ` stayed
/// `ſ` instead of folding to `s`, `ı` to `i`, `µ` to `μ`, final
/// sigma to `σ` — so a `ſame.mcr` row sorted away from its
/// `Same.mcr` case twin, past `t.mcr`, instead of grouping with
/// it. Without decomposition the same visible macro name spelled
/// precomposed (`Ế.mcr`) and decomposed (`E` + circumflex + acute,
/// as macOS file names and some IMEs deliver) sorted into
/// different neighbourhoods — the precomposed spelling past
/// `f.mcr`, its decomposed twin beside `e.mcr` — and a name with
/// an NBSP sorted away from its plain-space twin. Decomposition
/// is canonical only: compatibility spellings (`ﬁ`, `ß`) stay
/// themselves, like the other type-ahead surfaces.
pub fn fold_launcher_text(text: &str) -> String {
    crate::menu_nav::fold_type_ahead_text(text)
        .chars()
        .map(openrecorder_engine::command::simple_fold_char)
        .collect()
}

/// `ListViewSorter.Compare` — case-insensitive text compare on the
/// clicked column (`SubItems[column].Text`; column 0 is `item.Text`).
/// Returns negative/0/positive like `IComparer.Compare`.
#[cfg(test)]
fn compare_text(a: &str, b: &str) -> std::cmp::Ordering {
    fold_launcher_text(a).cmp(&fold_launcher_text(b))
}

/// Apply one `lstHotKeys_ColumnClick` toggle: same column flips
/// asc<->desc, new column starts ascending (`Order` starts
/// `SortOrder.None`(0) -> first click sets Ascending(1)).
/// Returns `(column, ascending)`.
pub fn next_sort(column: i32, ascending: bool, clicked: i32) -> (i32, bool) {
    if clicked == column {
        (column, !ascending)
    } else {
        (clicked, true)
    }
}

/// Sort `rows` in place like `lstHotKeys.Sort()` — stable sort on the
/// display text of `column` (0 = hotkey, 1 = macro path), case-insensitive.
/// NOTE: sorting reorders the VIEW only; the underlying entry order (and
/// therefore `Hotkey{n}` numbering on save) is unchanged, matching C#.
/// Test-only — production sorting lives in the launcher binary's
/// `sorted_row_order` (it must order ghost rows too).
#[cfg(test)]
pub fn sort_rows(rows: &mut [LauncherRow], column: i32, ascending: bool) {
    let col = if column == 1 { 1 } else { 0 };
    rows.sort_by(|a, b| {
        let (ta, tb) = if col == 1 {
            (a.macro_path.as_str(), b.macro_path.as_str())
        } else {
            (a.hotkey.as_str(), b.hotkey.as_str())
        };
        let ord = compare_text(ta, tb);
        if ascending {
            ord
        } else {
            ord.reverse()
        }
    });
}

/// Map a sorted/display row index back to the entry index — needed
/// because `sort_rows` reorders rows while entries keep registry order.
/// Rows carry no identity in the .slint model, so callers keep a
/// parallel permutation (`view_order` in the launcher binary); this
/// helper builds it for a given sort state (stable sort of entry
/// indices by the same keys `rows_from_entries`+`sort_rows` produce).
/// Test-only — the launcher binary sorts row IDS via
/// `sorted_row_order` instead.
#[cfg(test)]
pub fn entry_order_for_sort(entries: &[HotkeyEntry], column: i32, ascending: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    let col = if column == 1 { 1 } else { 0 };
    order.sort_by(|&a, &b| {
        let ea = &entries[a];
        let eb = &entries[b];
        let ord = if col == 1 {
            // Display text first (ListViewSorter compares SubItems
            // text); encoded bytes break ties so two names that
            // differ only in non-UTF-8 bytes — identical lossy
            // display — still order deterministically.
            compare_text(&ea.path_display(), &eb.path_display()).then_with(|| {
                ea.path
                    .as_os_str()
                    .as_encoded_bytes()
                    .cmp(eb.path.as_os_str().as_encoded_bytes())
            })
        } else {
            // Sort on the DISPLAY string, not (vk,mods) — ListViewSorter
            // compares SubItems text.
            compare_text(&ea.hotkey_display(), &eb.hotkey_display())
        };
        if ascending {
            ord
        } else {
            ord.reverse()
        }
    });
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::{MOD_ALT, MOD_CTRL, MOD_SHIFT};
    use openrecorder_engine::{keys_representation, HotkeyModifiers};

    fn entry() -> HotkeyEntry {
        HotkeyEntry {
            vk: 0x58, // X
            modifier: MOD_CTRL | MOD_ALT,
            path: "C:\\macros\\test.mcr".into(),
            enabled: true,
            registered: false,
            extra: Default::default(),
        }
    }

    #[test]
    fn entry_display_matches_get_string_representation() {
        assert_eq!(
            entry().hotkey_display(),
            keys_representation(0x58, HotkeyModifiers(MOD_CTRL | MOD_ALT))
        );
        assert_eq!(entry().hotkey_display(), "Ctrl+Alt+X");
        // `GetStringRepresentation` has no "(none)" shortcut: Keys.None
        // ("None") is vk 0 — outside the IL-verified 48-57 D0-D9 strip
        // range, so the name survives whole -> "None".
        assert_eq!(HotkeyEntry::default().hotkey_display(), "None");
        assert!(HotkeyEntry::default().is_empty());
        // Row label is one bounded escaped line; the edit-field
        // spelling stays verbatim.
        let mut evil = entry();
        evil.path = "/tmp/evil\n\u{202e}\u{200b}x.mcr".into();
        assert_eq!(evil.path_label(), "/tmp/evil\\n\\u{202e}\\u{200b}x.mcr");
        assert_eq!(evil.path_display(), "/tmp/evil\n\u{202e}\u{200b}x.mcr");
        assert_eq!(entry().path_label(), entry().path_display());
        assert!(HotkeyEntry::default().enabled);
    }

    #[test]
    fn load_caps_huge_entry_list() {
        // A hand-edited/sync-duplicated launcher.json with tens of
        // thousands of entries must not hang startup: register_all's
        // per-entry chord_held scan is quadratic (50k entries took
        // ~17s) and the row model/refresh clone every entry. Load
        // keeps the first MAX_LAUNCHER_ENTRIES valid entries in
        // order; a list at/under the cap loads whole.
        let dir = std::env::temp_dir().join(format!("launcher-cap-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let write = |n: usize| {
            let mut json = String::from("{\"Hotkeys\":[");
            for i in 0..n {
                if i > 0 {
                    json.push(',');
                }
                json.push_str(&format!(
                    "{{\"Key\":{},\"Modifier\":0,\"Path\":\"m{i}.mcr\",\"Enabled\":true}}",
                    65 + (i % 26)
                ));
            }
            json.push_str("],\"StartLauncherMinimized\":false}");
            fs::write(&path, json).unwrap();
        };
        write(MAX_LAUNCHER_ENTRIES + 500);
        let loaded = LauncherStore::load_from(&path);
        assert_eq!(loaded.entries.len(), MAX_LAUNCHER_ENTRIES);
        assert_eq!(loaded.entries[0].path, Path::new("m0.mcr"));
        assert_eq!(
            loaded.entries[MAX_LAUNCHER_ENTRIES - 1].path,
            format!("m{}.mcr", MAX_LAUNCHER_ENTRIES - 1)
        );
        assert!(!loaded.start_minimized);
        write(MAX_LAUNCHER_ENTRIES);
        assert_eq!(
            LauncherStore::load_from(&path).entries.len(),
            MAX_LAUNCHER_ENTRIES
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("launcher-test-{}", std::process::id()));
        let path = dir.join("launcher.json");
        let mut store = LauncherStore::default();
        store.entries.push(entry());
        store.entries.push(HotkeyEntry {
            vk: 0x70,
            modifier: MOD_SHIFT,
            path: "rel/path.mcr".into(),
            enabled: false,
            registered: false,
            extra: Default::default(),
        });
        store.save_to(&path).unwrap();

        let loaded = LauncherStore::load_from(&path);
        assert_eq!(loaded.entries, store.entries);
        assert_eq!(loaded.entries[0].hotkey_display(), "Ctrl+Alt+X");
        assert!(!loaded.entries[1].enabled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_to_app_config_dir_is_owner_only() {
        // The launcher save can be the first write of a launch, so
        // it must not mint the app config dir group/world-traversable
        // (0755 under a typical umask) and leave it that way until an
        // engine store save happens to tighten it: the stores inside
        // are owner-only, but a traversable dir lets another local
        // user enumerate entries and reach anything wider (a legacy
        // store, a backup slot, a macro saved there). A legacy
        // wide-open app dir is tightened on save, like the engine's
        // own ensure; an unrelated directory keeps its mode.
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("launcher-test-configdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // Fresh: created owner-only, ancestors untouched.
        let fresh = root.join("fresh").join("OpenMacroRecorder");
        LauncherStore::default()
            .save_to(&fresh.join("launcher.json"))
            .unwrap();
        assert_eq!(mode(&fresh), 0o700, "fresh config dir must be owner-only");

        // Legacy wide-open: tightened, owner bits preserved.
        let legacy = root.join("legacy").join("OpenMacroRecorder");
        fs::create_dir_all(&legacy).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755)).unwrap();
        LauncherStore::default()
            .save_to(&legacy.join("launcher.json"))
            .unwrap();
        assert_eq!(mode(&legacy), 0o700, "legacy config dir must be tightened");

        // Unrelated (user/test-chosen) dir: never chmod-ed.
        let other = root.join("elsewhere");
        fs::create_dir_all(&other).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
        LauncherStore::default()
            .save_to(&other.join("launcher.json"))
            .unwrap();
        assert_eq!(mode(&other), 0o755, "unrelated dir keeps its mode");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bom_store_still_loads() {
        // Same BOM/UTF-16 editor-save hazard as the engine stores:
        // defaults here meant every launcher hotkey vanished, then
        // the save-on-close overwrote the file with the empty store.
        let dir = std::env::temp_dir().join(format!("launcher-test-bom-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            b"\xef\xbb\xbf{\"Hotkeys\":[{\"Key\":88,\"Modifier\":3,\"Path\":\"a.mcr\",\"Enabled\":true}]}",
        )
        .unwrap();
        let loaded = LauncherStore::load_from(&path);
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].path, Path::new("a.mcr"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn garbage_modifier_bits_masked_on_load() {
        let dir = std::env::temp_dir().join(format!("launcher-test-mods-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":88,"Modifier":999999,"Path":"a.mcr","Enabled":true}]}"#,
        )
        .unwrap();
        let loaded = LauncherStore::load_from(&path);
        assert_eq!(loaded.entries[0].modifier, 999_999 & 0xF);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn garbage_vk_entries_load_unbound_and_heal_on_save() {
        // A hand-edited `Key` outside the byte range a virtual-key
        // code can occupy (negative, 256, 999999, i32 extremes, the
        // same as a numeric string) can never register, yet
        // `is_empty` only tests `vk == 0`, so the entry stayed
        // "bound": the row rendered a truncated chord ("Ctrl+" /
        // ""), EditHotkey showed "None"/"?" while OK wrote the
        // garbage back, registration was attempted on a chord no
        // backend can arm (macOS even reported it registered), and
        // save-on-close persisted it forever. Mirror the settings
        // hotkey sanitize: drop the VK alone to unbound (0),
        // preserving path/enabled/masked modifiers and every valid
        // entry — including deliberate vk=0 rows (several may
        // coexist; none registers) and duplicate valid chords
        // (first-wins registration is the runtime's business).
        let dir = std::env::temp_dir().join(format!("launcher-test-vk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let original = r#"{"Hotkeys":[
            {"Key":-1,"Modifier":2,"Path":"a.mcr","Enabled":true},
            {"Key":256,"Modifier":0,"Path":"b.mcr","Enabled":false},
            {"Key":999999,"Modifier":999999,"Path":"c.mcr","Enabled":true},
            {"Key":2147483647,"Modifier":1,"Path":"d.mcr","Enabled":true},
            {"Key":-2147483648,"Modifier":1,"Path":"e.mcr","Enabled":true},
            {"Key":"999999","Modifier":1,"Path":"f.mcr","Enabled":true},
            {"Key":88,"Modifier":2,"Path":"g.mcr","Enabled":true},
            {"Key":226,"Modifier":15,"Path":"h.mcr","Enabled":true},
            {"Key":255,"Modifier":0,"Path":"i.mcr","Enabled":true},
            {"Key":0,"Modifier":0,"Path":"j.mcr","Enabled":true},
            {"Key":0,"Modifier":2,"Path":"k.mcr","Enabled":true},
            {"Key":88,"Modifier":2,"Path":"l.mcr","Enabled":true}
        ],"StartLauncherMinimized":false}"#;
        fs::write(&path, original).unwrap();
        let loaded = LauncherStore::load_from(&path);
        assert_eq!(loaded.entries.len(), 12);
        let vks: Vec<i32> = loaded.entries.iter().map(|e| e.vk).collect();
        assert_eq!(vks, vec![0, 0, 0, 0, 0, 0, 88, 226, 255, 0, 0, 88]);
        // Per-field: siblings of a garbage VK survive untouched.
        assert_eq!(loaded.entries[0].path, Path::new("a.mcr"));
        assert!(loaded.entries[0].enabled);
        assert_eq!(loaded.entries[0].modifier, 2);
        assert!(!loaded.entries[1].enabled);
        assert_eq!(loaded.entries[2].modifier, 999_999 & 0xF);
        assert!(loaded.entries[..6].iter().all(|e| e.is_empty()));
        assert_eq!(loaded.entries[6].hotkey_display(), "Ctrl+X");
        assert!(!loaded.start_minimized);

        // The sanitized load is lossy, so save-on-close preserves
        // the garbage original as `.bak` and writes healed values.
        loaded.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );
        let reloaded = LauncherStore::load_from(&path);
        assert_eq!(reloaded.entries, loaded.entries);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn garbage_vk_never_written_on_save() {
        // Save-side mirror of the settings sanitize: an in-memory
        // garbage chord (however it got there) must not let the app
        // itself mint `Key:999999` / unmasked-modifier garbage into
        // the store. The caller's store is untouched; valid entries
        // (incl. Win-bit modifiers and OEM VKs) write verbatim.
        let dir = std::env::temp_dir().join(format!("launcher-test-vksave-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let mut store = LauncherStore::default();
        store.entries.push(HotkeyEntry {
            vk: 999_999,
            modifier: -1,
            path: "a.mcr".into(),
            enabled: true,
            registered: false,
            extra: Default::default(),
        });
        store.entries.push(HotkeyEntry {
            vk: 226,
            modifier: 15,
            path: "b.mcr".into(),
            enabled: true,
            registered: false,
            extra: Default::default(),
        });
        store.save_to(&path).unwrap();
        assert_eq!(store.entries[0].vk, 999_999, "caller store untouched");
        let loaded = LauncherStore::load_from(&path);
        assert_eq!((loaded.entries[0].vk, loaded.entries[0].modifier), (0, 15));
        assert_eq!(
            (loaded.entries[1].vk, loaded.entries[1].modifier),
            (226, 15)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_and_corrupt_load_as_default() {
        let dir = std::env::temp_dir().join(format!("launcher-test-bad-{}", std::process::id()));
        let missing = dir.join("nope.json");
        assert_eq!(LauncherStore::load_from(&missing), LauncherStore::default());

        fs::create_dir_all(&dir).unwrap();
        let corrupt = dir.join("bad.json");
        fs::write(&corrupt, "{not json").unwrap();
        assert_eq!(LauncherStore::load_from(&corrupt), LauncherStore::default());
        // Saving over the corrupt store preserves its bytes as .bak.
        LauncherStore::default().save_to(&corrupt).unwrap();
        assert_eq!(fs::read(dir.join("bad.json.bak")).unwrap(), b"{not json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn salvage_truncated_launcher_store_keeps_entries() {
        // Torn write missing the final `]}`: bindings and the
        // minimized flag survive instead of resetting the store.
        let dir =
            std::env::temp_dir().join(format!("launcher-test-salvage-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":120,"Modifier":2,"Path":"a.mcr","Enabled":true}],"StartLauncherMinimized":false"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 1);
        assert_eq!(store.entries[0].path, Path::new("a.mcr"));
        assert!(!store.start_minimized);
        // Still corrupt on disk: save preserves the original as .bak.
        store.save_to(&path).unwrap();
        assert!(dir.join("launcher.json.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_minimized_defaults_true_and_nominimize_wins() {
        // C# registry default for StartLauncherMinimized is true.
        let store = LauncherStore::default();
        assert!(store.start_minimized);
        assert!(starts_minimized(&store, &[]));
        assert!(!starts_minimized(&store, &["nominimize".to_string()]));
        assert!(starts_minimized(&store, &["other".to_string()]));

        let off = LauncherStore {
            start_minimized: false,
            ..Default::default()
        };
        assert!(!starts_minimized(&off, &[]));
    }

    #[test]
    fn unknown_launcher_args_are_usage_errors_not_silent_starts() {
        fn argv(parts: &[&str]) -> Vec<String> {
            parts.iter().map(|s| s.to_string()).collect()
        }
        // Typo'd `nominimize`, other flags/positionals, extra and
        // empty arguments used to be dropped while the launcher
        // started (minimised, or forwarding ShowMe with exit 0).
        for (args, bad) in [
            (vec!["nominimze"], "nominimze"),
            (vec!["NoMinimize"], "NoMinimize"),
            (vec!["--nominimize"], "--nominimize"),
            (vec!["/nominimize"], "/nominimize"),
            (vec!["--bogus"], "--bogus"),
            (vec!["x.mcr"], "x.mcr"),
            (vec!["nominimize", "nominimize"], "nominimize"),
            (vec!["nominimize", "extra"], "extra"),
            (vec![""], ""),
            (vec!["nominimize", ""], ""),
            // Help/version only trigger as the first argument.
            (vec!["nominimize", "--help"], "--help"),
            (vec!["--", "--help"], "--help"),
            (vec!["--", "nominimze"], "nominimze"),
            (vec!["-psn_0_12345", "nominimze"], "nominimze"),
            // Each leading prefix is skipped at most once, in
            // LaunchServices order: a second `--`/`-psn_…` (or a
            // `-psn_…` after the separator) used to be silently
            // swallowed while the launcher started, unlike the
            // main binary where it is an unknown argument.
            (vec!["--", "--"], "--"),
            (vec!["--", "--", "nominimize"], "--"),
            (vec!["--", "-psn_0_12345"], "-psn_0_12345"),
            (vec!["-psn_0_1", "-psn_0_2", "nominimize"], "-psn_0_2"),
            (vec!["-psn_0_12345", "--", "--"], "--"),
        ] {
            assert_eq!(unknown_launcher_arg(&argv(&args)), Some(bad), "{args:?}");
        }
        // Everything documented/OS-injected stays accepted.
        for args in [
            vec![],
            vec!["nominimize"],
            vec!["--"],
            vec!["--", "nominimize"],
            // macOS LaunchServices injects -psn_… into bundled apps.
            vec!["-psn_0_12345"],
            vec!["-psn_0_12345", "nominimize"],
            // The injected prefix followed by the separator (the
            // `open --args -- nominimize` shape) still counts.
            vec!["-psn_0_12345", "--"],
            vec!["-psn_0_12345", "--", "nominimize"],
        ] {
            assert_eq!(unknown_launcher_arg(&argv(&args)), None, "{args:?}");
        }
        // The separator / -psn_ prefix still lets `nominimize` count.
        let store = LauncherStore::default();
        assert!(!starts_minimized(&store, &argv(&["--", "nominimize"])));
        assert!(!starts_minimized(
            &store,
            &argv(&["-psn_0_12345", "nominimize"])
        ));
        assert!(starts_minimized(&store, &argv(&["-psn_0_12345"])));
        assert!(!starts_minimized(
            &store,
            &argv(&["-psn_0_12345", "--", "nominimize"])
        ));
    }

    #[test]
    fn quoted_empty_launcher_arg_is_the_empty_argument_error() {
        fn argv(parts: &[&str]) -> Vec<String> {
            parts.iter().map(|s| s.to_string()).collect()
        }
        // The quoted-empty spelling (`openrecorder-launcher '""'`,
        // nested quoting copied from a script/task definition) is
        // the same expanded-away variable as a bare empty argument:
        // the GUI, runner, compile and `--play` surfaces already
        // report it as the empty/missing argument, and the launcher
        // caller prints its "empty argument" line for an empty
        // `unknown_launcher_arg`. It used to be reported as an
        // unknown argument literally named `""`, in every position
        // — first, extra after `nominimize`, after `--`, and after
        // a `-psn_…` prefix.
        for args in [
            vec!["\"\""],
            vec!["nominimize", "\"\""],
            vec!["--", "\"\""],
            vec!["-psn_0_12345", "\"\""],
            vec!["-psn_0_12345", "--", "\"\""],
        ] {
            assert_eq!(unknown_launcher_arg(&argv(&args)), Some(""), "{args:?}");
        }
        // Only ONE quote pair is the empty spelling: a
        // double-quoted empty name, a lone quote, a quoted real
        // path (the launcher takes no path argument) and a quoted
        // `nominimize` stay unknown arguments named verbatim.
        for args in [
            vec!["\"\"\"\""],
            vec!["\""],
            vec!["\"x.mcr\""],
            vec!["\"nominimize\""],
            vec!["nominimize", "\"x.mcr\""],
        ] {
            assert_eq!(
                unknown_launcher_arg(&argv(&args)),
                Some(args[args.len() - 1]),
                "{args:?}"
            );
        }
    }

    #[test]
    fn corrupt_entries_fields_fall_back_per_field() {
        // serde(default) on HotkeyEntry: a partial JSON object still loads.
        let e: HotkeyEntry = serde_json::from_str(r#"{"Key": 0, "Path": "x.mcr"}"#).unwrap();
        assert_eq!(e.vk, 0);
        assert_eq!(e.path, Path::new("x.mcr"));
        assert!(e.enabled); // field default
    }

    /// open-recorder-rs-53i: one malformed `Hotkeys[]` element must not
    /// wipe the whole store — valid entries and
    /// `StartLauncherMinimized` survive (previously the whole-document
    /// parse fell back to `unwrap_or_default()`).
    #[test]
    fn lenient_parse_keeps_valid_entries_and_minimized() {
        let dir = std::env::temp_dir().join(format!("launcher-53i-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{
                "Hotkeys": [
                    {"Key": 88, "Modifier": 2, "Path": "a.mcr", "Enabled": true},
                    {"Key": "not-a-number", "Path": "bad.mcr"},
                    42,
                    {"Key": 89, "Path": "b.mcr"}
                ],
                "StartLauncherMinimized": false
            }"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        // The garbage-Key entry survives field-by-field (vk falls
        // back to empty, its path is kept for re-binding); only the
        // non-object element is dropped.
        assert_eq!(store.entries.len(), 3);
        assert_eq!(store.entries[0].vk, 88);
        assert_eq!(store.entries[0].modifier, 2);
        assert_eq!(store.entries[1].vk, 0);
        assert_eq!(store.entries[1].path, Path::new("bad.mcr"));
        assert_eq!(store.entries[2].vk, 89);
        assert!(store.entries[2].enabled); // serde field default
        assert!(!store.start_minimized);

        // Damage confined to `Hotkeys` must not reset
        // `StartLauncherMinimized`, and vice versa.
        fs::write(
            &path,
            r#"{"Hotkeys": "oops", "StartLauncherMinimized": true}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert!(store.entries.is_empty());
        assert!(store.start_minimized);
        fs::write(&path, r#"{"Hotkeys": [], "StartLauncherMinimized": "yes"}"#).unwrap();
        let store = LauncherStore::load_from(&path);
        assert!(store.entries.is_empty());
        assert!(store.start_minimized); // word spelling loads as true

        // Non-object top level still yields pure defaults.
        fs::write(&path, r#"["Hotkeys"]"#).unwrap();
        assert_eq!(LauncherStore::load_from(&path), LauncherStore::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn garbage_fields_salvage_per_field_with_coercions() {
        // One wrong-typed field must not delete the whole binding:
        // unambiguous spellings coerce (registry-DWORD `Enabled: 0`
        // stays DISABLED instead of falling back to the enabled
        // default and arming the hotkey), uncoercible fields fall
        // back alone while chord/path siblings survive.
        let dir = std::env::temp_dir().join(format!("launcher-fields-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[
                {"Key":"88","Modifier":2.0,"Path":"a.mcr","Enabled":0},
                {"Key":89,"Modifier":"oops","Path":"b.mcr","Enabled":"false"},
                {"Key":90,"Modifier":1,"Path":123,"Enabled":true},
                {"Key":99999999999999999999,"Modifier":null,"Path":"d.mcr","Enabled":"yes"}
            ],"StartLauncherMinimized":0}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 4);
        assert_eq!(
            (
                store.entries[0].vk,
                store.entries[0].modifier,
                store.entries[0].enabled
            ),
            (88, 2, false)
        );
        assert_eq!(
            (
                store.entries[1].vk,
                store.entries[1].modifier,
                store.entries[1].enabled
            ),
            (89, 0, false)
        );
        assert_eq!(store.entries[1].path, Path::new("b.mcr"));
        assert_eq!(
            (store.entries[2].vk, store.entries[2].path.as_path()),
            (90, Path::new(""))
        );
        assert_eq!(
            (
                store.entries[3].vk,
                store.entries[3].modifier,
                store.entries[3].enabled
            ),
            (0, 0, true)
        );
        assert_eq!(store.entries[3].path, Path::new("d.mcr"));
        assert!(!store.start_minimized);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn modifier_name_spellings_do_not_arm_bare_key() {
        // `Modifier: "Ctrl"` is the spelling the chord label
        // shows; it used to fall back to 0 and arm the bare
        // key. Unknown tokens keep the 0 fallback.
        let dir = std::env::temp_dir().join(format!("launcher-modnames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[
                {"Key":88,"Modifier":"Ctrl","Path":"a.mcr","Enabled":true},
                {"Key":89,"Modifier":"shift+windows","Path":"b.mcr","Enabled":true},
                {"Key":90,"Modifier":"Ctrl+Banana","Path":"c.mcr","Enabled":true}
            ]}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries[0].modifier, 2);
        assert_eq!(store.entries[1].modifier, 4 | 8);
        assert_eq!(store.entries[2].modifier, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_name_spellings_load_as_named() {
        // `Key: "F9"` is the spelling the chord label shows; it
        // used to fall back to 0 and silently unbind the entry.
        // Unknown names keep the 0 fallback, and a numeric string
        // stays the numeric VK (`"5"` is VK 5, not D5).
        let dir = std::env::temp_dir().join(format!("launcher-keynames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[
                {"Key":"F9","Modifier":2,"Path":"a.mcr","Enabled":true},
                {"Key":"enter","Modifier":0,"Path":"b.mcr","Enabled":true},
                {"Key":"Banana","Modifier":0,"Path":"c.mcr","Enabled":true},
                {"Key":"5","Modifier":0,"Path":"d.mcr","Enabled":true}
            ]}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries[0].vk, 120);
        assert_eq!(store.entries[1].vk, 13);
        assert_eq!(store.entries[2].vk, 0);
        assert_eq!(store.entries[3].vk, 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn float_and_string_bool_spellings_do_not_arm_disabled_entries() {
        // The settings store coerces an integral float for a
        // boolean; the launcher bool coercion did not, so
        // `Enabled: 0.0` / `"0"` fell back to the enabled
        // default and ARMED a hotkey the user disabled (and
        // `StartLauncherMinimized: 0.0` started minimized
        // anyway). A decimal-float string key (`"88.0"`) likewise
        // unbound the entry. Value-preserving spellings heal on
        // save with no `.bak`; an oversize modifier clamps and
        // masks like the settings store, with the original
        // `.bak`-preserved as lossy.
        let dir = std::env::temp_dir().join(format!("launcher-spellings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[
                {"Key":"88.0","Modifier":2,"Path":"a.mcr","Enabled":0.0},
                {"Key":89,"Modifier":1,"Path":"b.mcr","Enabled":"0"},
                {"Key":90,"Modifier":1,"Path":"c.mcr","Enabled":" True "}
            ],"StartLauncherMinimized":0.0}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 3);
        assert_eq!(store.entries[0].vk, 88);
        assert!(!store.entries[0].enabled);
        assert!(!store.entries[1].enabled);
        assert!(store.entries[2].enabled);
        assert!(!store.start_minimized);
        store.save_to(&path).unwrap();
        assert!(
            !dir.join("launcher.json.bak").exists(),
            "value-preserving spellings need no backup"
        );
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"Enabled\": false"), "{json}");

        // Oversize modifier: clamped to the i32 bound, then the
        // load mask keeps the four real modifier bits, like a
        // settings modifier; the original spelling is lossy.
        let original =
            r#"{"Hotkeys":[{"Key":88,"Modifier":"3000000000","Path":"a.mcr","Enabled":true}]}"#;
        fs::write(&path, original).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries[0].modifier, 0xF);
        store.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn word_bool_spellings_do_not_arm_disabled_entries() {
        // The settings store loads the word spellings of a
        // boolean (`"no"`/`"off"`/`"disabled"`); the launcher
        // coercion did not, so `Enabled: "no"` fell back to
        // the enabled default and ARMED a hotkey the user
        // disabled, and `StartLauncherMinimized: "no"` started
        // minimized anyway. Value-preserving on save (no
        // `.bak`); a non-word string keeps the field fallback.
        let dir = std::env::temp_dir().join(format!("launcher-word-bools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[
                {"Key":88,"Modifier":2,"Path":"a.mcr","Enabled":"no"},
                {"Key":89,"Modifier":1,"Path":"b.mcr","Enabled":" Off "},
                {"Key":90,"Modifier":1,"Path":"c.mcr","Enabled":"disabled"},
                {"Key":115,"Modifier":1,"Path":"d.mcr","Enabled":"yes"},
                {"Key":116,"Modifier":1,"Path":"e.mcr","Enabled":"on"},
                {"Key":117,"Modifier":1,"Path":"f.mcr","Enabled":"enabled"}
            ],"StartLauncherMinimized":"no"}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        let enabled: Vec<bool> = store.entries.iter().map(|e| e.enabled).collect();
        assert_eq!(enabled, [false, false, false, true, true, true]);
        assert!(!store.start_minimized);
        store.save_to(&path).unwrap();
        assert!(
            !dir.join("launcher.json.bak").exists(),
            "value-preserving spellings need no backup"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lossy_valid_store_is_bak_preserved_on_save() {
        // Valid JSON whose load drops/defaults content (a
        // non-object element, a garbage field) used to be silently
        // overwritten by the save-on-close — the corrupt-store guard
        // saw a valid document. The original must land in `.bak`;
        // a clean store (including one just rewritten) preserves
        // nothing new.
        let dir = std::env::temp_dir().join(format!("launcher-lossy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let original = r#"{"Hotkeys":[
            {"Key":88,"Modifier":2,"Path":"a.mcr","Enabled":true,"FutureField":1},
            42,
            {"Key":"oops","Path":"b.mcr"}
        ],"StartLauncherMinimized":false,"FutureTop":true}"#;
        fs::write(&path, original).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 2);
        store.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );
        // The rewritten file is clean: saving again keeps the same
        // .bak (the garbage original), it is not replaced.
        LauncherStore::load_from(&path).save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );

        // A clean store never creates a .bak — legitimate deletions
        // included.
        let clean = dir.join("clean.json");
        store.save_to(&clean).unwrap();
        LauncherStore::default().save_to(&clean).unwrap();
        assert!(!dir.join("clean.json.bak").exists());

        // Value-preserving coercions are not lossy either.
        let coerced = dir.join("coerced.json");
        fs::write(
            &coerced,
            r#"{"Hotkeys":[{"Key":"88","Modifier":2,"Path":"a.mcr","Enabled":0}],"StartLauncherMinimized":0}"#,
        )
        .unwrap();
        LauncherStore::load_from(&coerced)
            .save_to(&coerced)
            .unwrap();
        assert!(!dir.join("coerced.json.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn padded_known_keys_load_heal_and_ambiguous_stay_foreign() {
        // A padded `" Enabled "` was a foreign key: the entry
        // loaded with the enabled default and ARMED a hotkey the
        // user disabled. One unambiguous padded spelling of a
        // known key (top-level or per-entry) now loads as that
        // key and heals on save, value-preserving with no
        // `.bak`; ambiguous spellings stay foreign verbatim.
        let dir = std::env::temp_dir().join(format!("launcher-padded-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{" Hotkeys ":[{" Key ":88,"Modifier":2," Path ":"a.mcr"," Enabled ":false}]," StartLauncherMinimized ":false}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 1);
        assert_eq!(store.entries[0].vk, 88);
        assert!(
            !store.entries[0].enabled,
            "padded Enabled:false must not arm"
        );
        assert_eq!(store.entries[0].path, Path::new("a.mcr"));
        assert!(!store.start_minimized);
        store.save_to(&path).unwrap();
        assert!(
            !dir.join("launcher.json.bak").exists(),
            "value-preserving padded heal needs no backup"
        );
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"Enabled\": false"), "{json}");
        assert!(!json.contains("\" Enabled \""), "{json}");
        assert!(!json.contains("\" Hotkeys \""), "{json}");

        // Exact key present: exact wins, padded stays verbatim
        // in the entry's foreign keys.
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":88,"Path":"a.mcr","Enabled":false," Enabled ":true}]}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert!(!store.entries[0].enabled);
        assert_eq!(
            store.entries[0].extra.get(" Enabled "),
            Some(&serde_json::json!(true))
        );
        store.save_to(&path).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("\" Enabled \""));
        assert!(!dir.join("launcher.json.bak").exists());

        // Two padded spellings conflict: neither guessed, both
        // stay verbatim (the field keeps its default).
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":88,"Path":"a.mcr"," Enabled":false,"Enabled ":true}]}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(
            store.entries[0].extra.get(" Enabled"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            store.entries[0].extra.get("Enabled "),
            Some(&serde_json::json!(true))
        );
        store.save_to(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\" Enabled\""), "{json}");
        assert!(json.contains("\"Enabled \""), "{json}");
        assert!(!dir.join("launcher.json.bak").exists());

        // A clamped padded value is lossy like its exact
        // spelling: original `.bak`-preserved.
        let original =
            r#"{"Hotkeys":[{"Key":88," Modifier ":"3000000000","Path":"a.mcr","Enabled":true}]}"#;
        fs::write(&path, original).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries[0].modifier, 0xF);
        store.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_and_case_variant_keys_survive_load_save() {
        // Same standard as settings.json: a hand-edited case-variant
        // spelling of a known key (`hotkeys`, entry `enabled`) is
        // that key — not a foreign key to ignore forever (an
        // ignored `enabled:false` would ARM the hotkey) — and
        // genuinely unknown/future keys, top-level and per-entry,
        // stay verbatim across a save instead of surviving only in
        // a `.bak`. The variant heal `.bak`-preserves the original
        // spelling; an unknown-only document needs no `.bak`.
        let dir = std::env::temp_dir().join(format!("launcher-variant-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let original = r#"{"hotkeys":[{"key":88,"modifier":2,"path":"a.mcr","enabled":false,"FutureField":{"x":1}}],"startlauncherminimized":false,"FutureTop":[1,2]}"#;
        fs::write(&path, original).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 1);
        assert_eq!(
            (
                store.entries[0].vk,
                store.entries[0].modifier,
                store.entries[0].enabled
            ),
            (88, 2, false)
        );
        assert_eq!(store.entries[0].path, Path::new("a.mcr"));
        assert!(!store.start_minimized);
        store.save_to(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        for kept in [
            "\"Hotkeys\"",
            "\"Key\": 88",
            "\"Enabled\": false",
            "\"StartLauncherMinimized\": false",
            "\"FutureField\"",
            "\"FutureTop\"",
        ] {
            assert!(json.contains(kept), "{kept} missing from {json}");
        }
        for healed in ["\"hotkeys\"", "\"enabled\"", "\"startlauncherminimized\""] {
            assert!(!json.contains(healed), "{healed} shadow left in {json}");
        }
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );
        // Reload + save is stable and does not replace the `.bak`.
        LauncherStore::load_from(&path).save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );

        // Exact canonical spelling is authoritative over a variant
        // shadow, top-level and per-entry.
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"key":89,"Path":"a.mcr","Enabled":true,"enabled":false}],"hotkeys":[],"StartLauncherMinimized":true,"startlauncherminimized":false}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 1);
        assert_eq!(store.entries[0].vk, 65);
        assert!(store.entries[0].enabled);
        assert!(store.start_minimized);

        // Unknown keys alone: preserved verbatim, no `.bak` — and
        // an unknown key a foreign writer adds after our load is
        // still there after our save (top-level merge reads the
        // current document, like settings).
        let plain = dir.join("plain.json");
        fs::write(
            &plain,
            r#"{"Hotkeys":[{"Key":88,"Path":"a.mcr","FutureField":1}],"FutureTop":true}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&plain);
        fs::write(
            &plain,
            r#"{"Hotkeys":[{"Key":88,"Path":"a.mcr","FutureField":1}],"FutureTop":true,"ForeignAdded":2}"#,
        )
        .unwrap();
        store.save_to(&plain).unwrap();
        let json = fs::read_to_string(&plain).unwrap();
        for kept in ["\"FutureField\"", "\"FutureTop\"", "\"ForeignAdded\""] {
            assert!(json.contains(kept), "{kept} missing from {json}");
        }
        assert!(!dir.join("plain.json.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_known_edits_after_load_survive_save() {
        // Same standard as the settings per-key merge: a known-key
        // or entry edit another writer makes after our load must
        // not lose to our whole-store save-on-close when this
        // session did not touch that part. Foreign entry edits,
        // additions and removals, a `StartLauncherMinimized` flip
        // and a foreign top-level key all survive an unchanged
        // save.
        let dir = std::env::temp_dir().join(format!("launcher-foreignedit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"Modifier":2,"Path":"a.mcr","Enabled":true},{"Key":66,"Modifier":2,"Path":"b.mcr","Enabled":true}],"StartLauncherMinimized":true}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        // Foreign writer: disable A (case-variant spelling), drop
        // B, add C, flip minimized, add an unknown top-level key.
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"Modifier":2,"Path":"a.mcr","enabled":false},{"Key":67,"Modifier":1,"Path":"c.mcr","Enabled":true,"FutureField":7}],"StartLauncherMinimized":false,"ForeignTop":1}"#,
        )
        .unwrap();
        store.save_to(&path).unwrap();
        let reloaded = LauncherStore::load_from(&path);
        assert_eq!(reloaded.entries.len(), 2, "{reloaded:?}");
        assert_eq!(reloaded.entries[0].path, Path::new("a.mcr"));
        assert!(!reloaded.entries[0].enabled);
        assert_eq!(reloaded.entries[1].path, Path::new("c.mcr"));
        assert_eq!(
            reloaded.entries[1].extra.get("FutureField"),
            Some(&serde_json::json!(7))
        );
        assert!(!reloaded.start_minimized);
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("\"ForeignTop\""));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The three-way merge is a read-modify-write: without a
    /// cross-process lock two copies saving together can each
    /// merge from the pre-save document and the later rename
    /// loses the earlier copy's changes. The save must wait for
    /// the store lock (bounded), and if the holder outlasts the
    /// bound it must fail open — write unlocked, never hang the
    /// UI or drop the save.
    #[cfg(any(unix, windows))]
    #[test]
    fn launcher_store_save_waits_for_store_lock_and_fails_open() {
        let dir = std::env::temp_dir().join(format!("launcher-storelock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(&path, r#"{"Hotkeys":[],"StartLauncherMinimized":true}"#).unwrap();
        let mut store = LauncherStore::load_from(&path);
        store.start_minimized = false;

        // Another process mid-commit holds the lock: a contended
        // acquire gives up at its bound instead of blocking.
        let holder = acquire_launcher_store_lock(&path, Duration::from_secs(1))
            .expect("store lock takeable");
        assert!(
            acquire_launcher_store_lock(&path, Duration::from_millis(50)).is_none(),
            "contended lock must time out, not block or double-take"
        );

        // The save waits for the holder rather than merging from
        // the stale document and renaming over its commit.
        let (tx, rx) = mpsc::channel();
        let save_path = path.clone();
        let saver = std::thread::spawn(move || {
            let result = store.save_to_with_lock_timeout(&save_path, Duration::from_secs(10));
            let _ = tx.send(result);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "save must wait while another holder owns the store lock"
        );
        assert!(
            fs::read_to_string(&path).unwrap().contains("true"),
            "no write may land while the lock is held elsewhere"
        );
        drop(holder);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("save completes once the lock is released")
            .unwrap();
        saver.join().unwrap();
        assert!(!LauncherStore::load_from(&path).start_minimized);

        // Fail-open: a holder that outlasts the save's bound does
        // not block or fail the save — it proceeds unlocked at
        // the pre-lock race exposure.
        let holder = acquire_launcher_store_lock(&path, Duration::from_secs(1))
            .expect("store lock retakeable");
        let mut store = LauncherStore::load_from(&path);
        store.start_minimized = true;
        let started = Instant::now();
        store
            .save_to_with_lock_timeout(&path, Duration::from_millis(50))
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "fail-open save must not wait out the holder"
        );
        assert!(LauncherStore::load_from(&path).start_minimized);
        drop(holder);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The registry export that follows a save must describe the
    /// merged document that was just written — not this session's
    /// in-memory store, which lacks foreign edits the merge kept —
    /// and it must run while the store lock is still held, or a
    /// second copy can write and export a newer state that this
    /// copy's stale export then overwrites.
    #[test]
    fn launcher_store_export_sees_merged_state_under_lock() {
        let dir =
            std::env::temp_dir().join(format!("launcher-exportmerged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"Modifier":2,"Path":"a.mcr","Enabled":true}],"StartLauncherMinimized":true}"#,
        )
        .unwrap();
        let store = LauncherStore::load_from(&path);
        // Foreign writer adds an entry and flips the flag after
        // our load; this session changed nothing.
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"Modifier":2,"Path":"a.mcr","Enabled":true},{"Key":66,"Modifier":2,"Path":"b.mcr","Enabled":true}],"StartLauncherMinimized":false}"#,
        )
        .unwrap();

        let exported = std::cell::RefCell::new(None);
        let merged = store
            .save_to_with_export(&path, LAUNCHER_STORE_LOCK_TIMEOUT, |merged| {
                #[cfg(any(unix, windows))]
                assert!(
                    acquire_launcher_store_lock(&path, Duration::from_millis(50)).is_none(),
                    "export must run while the store lock is held"
                );
                *exported.borrow_mut() = Some(merged.clone());
            })
            .unwrap();
        let exported = exported.into_inner().expect("export ran");
        assert_eq!(exported.entries.len(), 2, "foreign entry must be exported");
        assert!(!exported.start_minimized, "foreign flag must be exported");
        assert_eq!(merged.entries.len(), 2);
        assert!(!merged.start_minimized);
        let on_disk = LauncherStore::load_from(&path);
        assert_eq!(on_disk.entries.len(), exported.entries.len());
        assert_eq!(on_disk.start_minimized, exported.start_minimized);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_changes_win_only_where_the_session_changed_them() {
        // The merge is three-way: parts this session changed win,
        // parts it did not take the current disk state. An entry
        // this session deleted stays deleted even when a foreign
        // writer edited it after load; an entry both sides edited
        // merges field by field; additions from both sides are
        // kept.
        let dir =
            std::env::temp_dir().join(format!("launcher-foreignmerge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"Modifier":2,"Path":"a.mcr","Enabled":true},{"Key":66,"Modifier":2,"Path":"b.mcr","Enabled":true},{"Key":68,"Modifier":2,"Path":"d.mcr","Enabled":true}],"StartLauncherMinimized":true}"#,
        )
        .unwrap();
        let mut store = LauncherStore::load_from(&path);
        // Session: delete A, retarget B, add E. Minimized untouched.
        store.entries.remove(0);
        store.entries[0].path = PathBuf::from("b2.mcr");
        store.entries.push(HotkeyEntry {
            vk: 69,
            modifier: 2,
            path: PathBuf::from("e.mcr"),
            enabled: true,
            registered: false,
            extra: Default::default(),
        });
        // Foreign writer: edit A, disable B, add C, flip minimized.
        fs::write(
            &path,
            r#"{"Hotkeys":[{"Key":65,"Modifier":2,"Path":"a-foreign.mcr","Enabled":true},{"Key":66,"Modifier":2,"Path":"b.mcr","Enabled":false},{"Key":68,"Modifier":2,"Path":"d.mcr","Enabled":true},{"Key":67,"Modifier":1,"Path":"c.mcr","Enabled":true}],"StartLauncherMinimized":false}"#,
        )
        .unwrap();
        store.save_to(&path).unwrap();
        let reloaded = LauncherStore::load_from(&path);
        let paths: Vec<&Path> = reloaded.entries.iter().map(|e| e.path.as_path()).collect();
        assert_eq!(
            paths,
            vec![
                Path::new("b2.mcr"),
                Path::new("d.mcr"),
                Path::new("c.mcr"),
                Path::new("e.mcr")
            ],
            "{reloaded:?}"
        );
        // B: session path + foreign enabled, merged per field.
        assert!(!reloaded.entries[0].enabled);
        assert!(!reloaded.start_minimized);

        // A deliberate session change to a known key wins over a
        // foreign edit of the same key.
        let mut store = LauncherStore::load_from(&path);
        store.start_minimized = true;
        fs::write(&path, r#"{"Hotkeys":[],"StartLauncherMinimized":false}"#).unwrap();
        store.save_to(&path).unwrap();
        assert!(LauncherStore::load_from(&path).start_minimized);

        // No load snapshot in this process (constructed store,
        // first-run/import save): the store writes whole, as
        // before — only foreign top-level keys are preserved.
        let fresh = dir.join("fresh.json");
        fs::write(
            &fresh,
            r#"{"Hotkeys":[{"Key":65,"Path":"foreign.mcr"}],"StartLauncherMinimized":false,"ForeignTop":1}"#,
        )
        .unwrap();
        LauncherStore::default().save_to(&fresh).unwrap();
        let reloaded = LauncherStore::load_from(&fresh);
        assert!(reloaded.entries.is_empty());
        assert!(reloaded.start_minimized);
        assert!(fs::read_to_string(&fresh)
            .unwrap()
            .contains("\"ForeignTop\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn over_cap_store_is_bak_preserved_on_save() {
        // Load truncates past MAX_LAUNCHER_ENTRIES; without a .bak
        // the save-on-close permanently deleted the tail entries
        // from a perfectly valid file.
        let dir = std::env::temp_dir().join(format!("launcher-overcap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let mut json = String::from("{\"Hotkeys\":[");
        for i in 0..=MAX_LAUNCHER_ENTRIES {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"Key\":65,\"Modifier\":0,\"Path\":\"m{i}.mcr\",\"Enabled\":true}}"
            ));
        }
        json.push_str("]}");
        fs::write(&path, &json).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), MAX_LAUNCHER_ENTRIES);
        store.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            json
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_utf8_path_bytes_keep_entry_and_siblings() {
        // A legacy-codepage byte inside one Path (0xE9 = é in
        // Windows-1252) must not reset the store: the entry and its
        // siblings load, the byte decodes as the ANSI char.
        let dir = std::env::temp_dir().join(format!("launcher-nonutf8-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let mut bytes = br#"{"Hotkeys":[{"Key":88,"Modifier":2,"Path":"caf"#.to_vec();
        bytes.push(0xE9);
        bytes.extend_from_slice(br#".mcr","Enabled":true},{"Key":89,"Path":"b.mcr"}]}"#);
        fs::write(&path, &bytes).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entries[0].path, Path::new("café.mcr"));
        assert_eq!(store.entries[1].path, Path::new("b.mcr"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sort_rows_and_entry_order_agree() {
        let mut entries = vec![
            HotkeyEntry {
                vk: 0x58,
                modifier: 0,
                path: "b.mcr".into(),
                enabled: true,
                registered: false,
                extra: Default::default(),
            },
            HotkeyEntry {
                vk: 0x59,
                modifier: 0,
                path: "A.mcr".into(),
                enabled: true,
                registered: false,
                extra: Default::default(),
            },
            HotkeyEntry {
                vk: 0x5A,
                modifier: MOD_CTRL,
                path: "c.mcr".into(),
                enabled: true,
                registered: false,
                extra: Default::default(),
            },
        ];
        // display: "X", "Y", "Ctrl+Z" -> ascending hotkey sort: Ctrl+Z, X, Y
        let order = entry_order_for_sort(&entries, 0, true);
        assert_eq!(order, vec![2, 0, 1]);

        let mut rows = rows_from_entries(&entries, None);
        sort_rows(&mut rows, 0, true);
        assert_eq!(rows[0].hotkey, "Ctrl+Z");
        assert_eq!(rows[1].hotkey, "X");
        assert_eq!(rows[2].hotkey, "Y");

        // Macro column, descending, case-insensitive: c.mcr, b.mcr, A.mcr
        let order = entry_order_for_sort(&entries, 1, false);
        assert_eq!(order, vec![2, 0, 1]);

        // next_sort toggle semantics (ColumnClick handler).
        assert_eq!(next_sort(0, true, 0), (0, false));
        assert_eq!(next_sort(0, false, 1), (1, true));
        // Fold-only variants fold to their regular letter while
        // the full-lowercase expansion of `İ` is kept.
        assert_eq!(fold_launcher_text("ſıµς"), "siμσ");
        assert_eq!(fold_launcher_text("İ"), "i̇");
        // Canonical spellings of one visible name fold identically
        // (precomposed vs decomposed; marks typed out of canonical
        // order reorder by combining class), and a space separator
        // folds to a plain Space; compatibility spellings stay
        // distinct.
        assert_eq!(
            fold_launcher_text("Ế.mcr"),
            fold_launcher_text("E\u{302}\u{301}.mcr")
        );
        assert_eq!(
            fold_launcher_text("E\u{302}\u{323}.mcr"),
            fold_launcher_text("Ệ.mcr")
        );
        assert_eq!(fold_launcher_text("a\u{a0}b.mcr"), "a b.mcr");
        assert_eq!(fold_launcher_text("ß.mcr"), "ß.mcr");
        entries.clear();
    }

    #[test]
    fn load_migrates_resolvable_relative_paths_only() {
        // Pre-existing entries persisted with a relative spelling
        // (typed before commit-time absolutizing, hand-edited JSON,
        // or imported from the registry) replay against whatever cwd
        // the next launcher process happens to start in — autostart /
        // Run key / terminal all differ — so the `File.Exists` gate
        // silently fails, or a same-named file elsewhere plays. On
        // load, a relative entry that resolves to a real file under
        // THIS cwd is pinned absolute (lexically, same spelling);
        // anything else — unresolvable relative, absolute, URL,
        // empty — keeps its exact spelling: no guessing, no deletion.
        // Load itself must not rewrite the store file; the migrated
        // spelling persists through the existing save-on-close.
        let name = format!("orw-launcher-migrate-{}.mcr", std::process::id());
        fs::write(&name, "Keyboard : A : KeyDown\n").unwrap();
        let dir = std::env::temp_dir().join(format!("launcher-migrate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("abs.mcr").to_string_lossy().into_owned();
        let missing = format!("orw-launcher-missing-{}.mcr", std::process::id());
        let json = format!(
            r#"{{"Hotkeys":[
                {{"Key":88,"Modifier":2,"Path":"./{name}","Enabled":true}},
                {{"Key":89,"Modifier":2,"Path":"{missing}","Enabled":true}},
                {{"Key":90,"Modifier":2,"Path":{abs:?},"Enabled":true}},
                {{"Key":91,"Modifier":2,"Path":"https://example.invalid/x.mcr","Enabled":true}},
                {{"Key":92,"Modifier":2,"Path":"","Enabled":true}}
            ],"StartLauncherMinimized":false}}"#
        );
        let path = dir.join("launcher.json");
        fs::write(&path, &json).unwrap();

        let loaded = LauncherStore::load_from(&path);
        let on_disk_after_load = fs::read_to_string(&path).unwrap();
        // Persist through the normal save path and reload: the pinned
        // spelling is stable, the rest still verbatim.
        loaded.save_to(&path).unwrap();
        let reloaded = LauncherStore::load_from(&path);
        let _ = fs::remove_file(&name);
        let _ = fs::remove_dir_all(&dir);

        let expected_abs = std::path::absolute(&name)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(loaded.entries.len(), 5);
        assert_eq!(loaded.entries[0].path, expected_abs);
        assert!(Path::new(&loaded.entries[0].path).is_absolute());
        assert_eq!(loaded.entries[1].path, missing);
        assert_eq!(loaded.entries[2].path, abs);
        assert_eq!(
            loaded.entries[3].path,
            Path::new("https://example.invalid/x.mcr")
        );
        assert_eq!(loaded.entries[4].path, Path::new(""));
        assert_eq!(on_disk_after_load, json, "load must not rewrite the store");
        assert_eq!(reloaded.entries, loaded.entries);
    }

    /// Non-UTF-8 entry paths round-trip verbatim through the JSON
    /// store (tagged byte array), two names differing only in the
    /// non-UTF-8 byte stay distinct entries, a UTF-8 sibling keeps
    /// the historical plain-string spelling, and the replay gate
    /// sees the real files. A legacy plain-string store loads
    /// unchanged and re-saves in the same plain form.
    #[cfg(unix)]
    #[test]
    fn non_utf8_entry_paths_roundtrip_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("launcher-nonutf8-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bad = dir.join(std::ffi::OsString::from_vec(b"bad-\xff.mcr".to_vec()));
        let twin = dir.join(std::ffi::OsString::from_vec(b"bad-\xfe.mcr".to_vec()));
        fs::write(&bad, "COMMENT : x\n").unwrap();
        fs::write(&twin, "COMMENT : y\n").unwrap();
        assert_eq!(bad.to_string_lossy(), twin.to_string_lossy());

        let store_path = dir.join("launcher.json");
        let mut store = LauncherStore::default();
        for (vk, path) in [
            (0x58, bad.clone()),
            (0x59, twin.clone()),
            (0x5A, dir.join("plain.mcr")),
        ] {
            store.entries.push(HotkeyEntry {
                vk,
                modifier: 0,
                path,
                enabled: true,
                registered: false,
                extra: Default::default(),
            });
        }
        store.save_to(&store_path).unwrap();
        let json = fs::read_to_string(&store_path).unwrap();
        // UTF-8 entry: unchanged plain-string format. Non-UTF-8: tagged bytes.
        assert!(
            json.contains("\"plain.mcr\"") || json.contains("plain.mcr"),
            "{json}"
        );
        assert!(json.contains("\"unix\""), "{json}");
        assert!(
            !json.contains('\u{fffd}'),
            "lossy spelling baked in: {json}"
        );

        let loaded = LauncherStore::load_from(&store_path);
        assert_eq!(loaded.entries, store.entries);
        assert_eq!(loaded.entries[0].path, bad);
        assert_eq!(loaded.entries[1].path, twin);
        assert_ne!(loaded.entries[0].path, loaded.entries[1].path);
        assert!(loaded.entries[0].macro_file_exists());
        assert!(loaded.entries[1].macro_file_exists());
        // Display is lossy-only; the stored path is not.
        assert!(loaded.entries[0].path_display().contains('\u{fffd}'));
        // Re-save is stable (no .bak: the tagged form round-trips).
        loaded.save_to(&store_path).unwrap();
        assert!(!dir.join("launcher.json.bak").exists());
        assert_eq!(LauncherStore::load_from(&store_path).entries, store.entries);

        // Legacy plain-string store: loads verbatim, re-saves plain.
        fs::write(
            &store_path,
            r#"{"Hotkeys":[{"Key":88,"Modifier":2,"Path":"a.mcr","Enabled":true}],"StartLauncherMinimized":false}"#,
        )
        .unwrap();
        let legacy = LauncherStore::load_from(&store_path);
        assert_eq!(legacy.entries[0].path, Path::new("a.mcr"));
        legacy.save_to(&store_path).unwrap();
        let json = fs::read_to_string(&store_path).unwrap();
        assert!(json.contains("\"Path\": \"a.mcr\""), "{json}");
        assert!(!json.contains("unix"), "{json}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A foreign platform tag (store synced from another OS) must
    /// not be guessed at: that field falls back to empty, siblings
    /// survive, and save `.bak`-preserves the original.
    #[cfg(unix)]
    #[test]
    fn foreign_tagged_entry_path_is_lossy_not_mangled() {
        let dir = std::env::temp_dir().join(format!("launcher-foreign-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher.json");
        let original = r#"{"Hotkeys":[{"Key":88,"Modifier":0,"Path":{"windows":[97,46,109,99,114]},"Enabled":true},{"Key":89,"Modifier":0,"Path":"b.mcr","Enabled":true}]}"#;
        fs::write(&path, original).unwrap();
        let store = LauncherStore::load_from(&path);
        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entries[0].path, Path::new(""));
        assert_eq!(store.entries[1].path, Path::new("b.mcr"));
        store.save_to(&path).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("launcher.json.bak")).unwrap(),
            original
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_probe_timeout_keeps_spelling_and_is_remembered() {
        // A stored relative spelling resolving through a dead
        // share: probing it blocks for the filesystem's own
        // timeout, and load runs synchronously at startup. The
        // batch must give up at the budget, pin the entries
        // already answered, keep the stuck spelling (and the
        // unattempted one behind it) verbatim — never deleted,
        // never treated as missing — and remember ONLY the stuck
        // spelling so the next load neither pays the budget again
        // nor parks another worker in the dead filesystem. The
        // stuck probe blocks on a channel the test releases, so
        // nothing sleeps.
        fn rel_entry(path: &str) -> HotkeyEntry {
            HotkeyEntry {
                vk: 88,
                modifier: 0,
                path: PathBuf::from(path),
                enabled: true,
                registered: false,
                extra: Default::default(),
            }
        }
        let timed_out: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);
        let mut entries = vec![
            rel_entry("fast-a.mcr"),
            rel_entry("slow.mcr"),
            rel_entry("fast-b.mcr"),
            rel_entry("missing.mcr"),
        ];
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let started = Instant::now();
        migrate_entry_paths_with(
            &mut entries,
            Duration::from_millis(250),
            &timed_out,
            move |path| {
                if path == Path::new("slow.mcr") {
                    // Park until the test releases us (bounded, so
                    // a failed assertion cannot wedge the suite).
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                    return true;
                }
                path != Path::new("missing.mcr")
            },
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "batch must not wait out the stuck probe: {:?}",
            started.elapsed()
        );
        // Answered before the budget: pinned absolute. Stuck and
        // behind-it: exact stored spelling, entry intact.
        assert_eq!(entries[0].path, std::path::absolute("fast-a.mcr").unwrap());
        assert_eq!(entries[1].path, Path::new("slow.mcr"));
        assert_eq!(entries[2].path, Path::new("fast-b.mcr"));
        assert_eq!(entries.len(), 4);
        {
            let registry = timed_out.lock().unwrap();
            let registry = registry.as_ref().unwrap();
            assert!(registry.contains_key(Path::new("slow.mcr")));
            assert!(!registry.contains_key(Path::new("fast-b.mcr")));
            assert!(!registry.contains_key(Path::new("fast-a.mcr")));
        }
        let _ = release_tx.send(());

        // Next load: the stuck spelling is skipped without probing
        // (unknown, not missing — still verbatim), and the
        // previously unattempted spelling now pins. `missing.mcr`
        // was never reached either; it answers false and stays.
        let probed: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        migrate_entry_paths_with(
            &mut entries,
            Duration::from_secs(5),
            &timed_out,
            move |path| {
                probed_in_worker.lock().unwrap().push(path.to_path_buf());
                path != Path::new("missing.mcr")
            },
        );
        assert_eq!(
            *probed.lock().unwrap(),
            [PathBuf::from("fast-b.mcr"), PathBuf::from("missing.mcr")]
        );
        assert_eq!(entries[1].path, Path::new("slow.mcr"));
        assert_eq!(entries[2].path, std::path::absolute("fast-b.mcr").unwrap());
        assert_eq!(entries[3].path, Path::new("missing.mcr"));
    }

    #[test]
    fn path_probe_skip_expires_dedupes_and_zero_budget_never_probes() {
        // An expired skip entry is probed again (the share may be
        // back — a timeout is not a permanent missing verdict),
        // identical spellings probe once, and a zero budget probes
        // nothing at all.
        let timed_out: Mutex<Option<HashMap<PathBuf, Instant>>> =
            Mutex::new(Some(HashMap::from([(
                PathBuf::from("back.mcr"),
                Instant::now() - Duration::from_secs(1),
            )])));
        let paths: Vec<PathBuf> = ["back.mcr", "gone.mcr", "gone.mcr"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let probed: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let answers =
            probe_paths_bounded_with(&paths, Duration::from_secs(5), &timed_out, move |path| {
                probed_in_worker.lock().unwrap().push(path.to_path_buf());
                path == Path::new("back.mcr")
            });
        assert_eq!(
            *probed.lock().unwrap(),
            [PathBuf::from("back.mcr"), PathBuf::from("gone.mcr")]
        );
        assert_eq!(answers, [Some(true), Some(false), Some(false)]);

        let answers = probe_paths_bounded_with(&paths, Duration::ZERO, &timed_out, |_| {
            panic!("zero budget must not probe")
        });
        assert_eq!(answers, [None, None, None]);
    }

    #[test]
    fn macro_file_exists_gate() {
        let mut e = entry();
        assert!(!e.macro_file_exists()); // path doesn't exist
        e.path = PathBuf::new();
        assert!(!e.macro_file_exists());
    }

    /// `replay_path` heals a trailing-separator spelling only to a
    /// real file: directory / missing / root spellings keep their
    /// exact form (and refused gate), and off Windows a literal
    /// backslash is part of the name, never a separator to strip.
    #[test]
    fn replay_path_heals_only_to_a_real_file() {
        let dir = std::env::temp_dir().join(format!("launcher-replaypath-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let mcr = dir.join("ok.mcr");
        fs::write(&mcr, "x").unwrap();
        let p = mcr.to_string_lossy().to_string();
        let mut e = entry();
        for spelling in [format!("{p}/"), format!("{p}//"), format!("{p}/.")] {
            e.path = PathBuf::from(&spelling);
            assert_eq!(e.replay_path().as_ref(), mcr.as_path(), "{spelling:?}");
            assert!(e.macro_file_exists(), "{spelling:?}");
            assert_eq!(
                e.path,
                PathBuf::from(&spelling),
                "stored spelling untouched"
            );
        }
        // Plain spelling stays borrowed-verbatim.
        e.path = mcr.clone();
        assert_eq!(e.replay_path().as_ref(), mcr.as_path());
        for spelling in [
            format!("{}/", dir.join("sub").display()),
            format!("{}/.", dir.join("sub").display()),
            format!("{}/", dir.join("nope.mcr").display()),
            "/".to_string(),
            "//".to_string(),
        ] {
            e.path = PathBuf::from(&spelling);
            assert_eq!(
                e.replay_path().as_ref(),
                Path::new(&spelling),
                "kept verbatim {spelling:?}"
            );
            assert!(!e.macro_file_exists(), "gate {spelling:?}");
        }
        #[cfg(unix)]
        {
            // A file literally named with a trailing backslash:
            // the backslash is its name, and `name/` heals to it.
            let literal = dir.join("lit\\.mcr");
            fs::write(&literal, "x").unwrap();
            e.path = literal.clone();
            assert_eq!(e.replay_path().as_ref(), literal.as_path());
            assert!(e.macro_file_exists());
            e.path = PathBuf::from(format!("{}/", literal.display()));
            assert_eq!(e.replay_path().as_ref(), literal.as_path());
            // Non-UTF-8 name heals by native bytes, not lossy text.
            use std::os::unix::ffi::OsStringExt;
            let bad = dir.join(std::ffi::OsString::from_vec(b"bad-\xff.mcr".to_vec()));
            fs::write(&bad, "x").unwrap();
            let mut spelled = bad.clone().into_os_string();
            spelled.push("/");
            e.path = PathBuf::from(spelled);
            assert_eq!(e.replay_path().as_ref(), bad.as_path());
            assert!(e.macro_file_exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
