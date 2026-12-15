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

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use openrecorder_engine::settings_store::config_dir;

#[cfg(test)]
use crate::LauncherRow;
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
pub const MAX_LAUNCHER_ENTRIES: usize = 4096;

const LAUNCHER_FILE: &str = "launcher.json";

/// `<config>/OpenMacroRecorder/launcher.json`.
pub fn launcher_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(LAUNCHER_FILE))
}

/// One `Hotkey{n}` registry value set — implementation of `MacroHotkey` minus the
/// the desktop UI `Control`/`Hotkey` plumbing (that lives in
/// `launcher_runtime.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// `FileMacroParser` resolves against the process CWD like C#
    /// `File.ReadLines`).
    pub path: String,
    /// `Hotkey{n}enabled` — the list checkbox; toggling registers or
    /// unregisters the OS hotkey (`MacroHotkey.IsEnabled` setter).
    pub enabled: bool,
    /// Runtime-only `Hotkey.Registered` flag — whether THIS entry's
    /// chord currently holds an OS registration. Not persisted (the
    /// C# flag is likewise runtime state rebuilt by `RegisterAllHotkeys`
    /// at startup).
    #[serde(skip)]
    pub registered: bool,
}

impl Default for HotkeyEntry {
    /// `new MacroHotkey(windowControl)` — `(Keys)0`, no modifiers,
    /// empty path, `isEnabled: true`.
    fn default() -> Self {
        Self {
            vk: 0,
            modifier: 0,
            path: String::new(),
            enabled: true,
            registered: false,
        }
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

    /// `MacroHotkey.Replay`'s `File.Exists(Macropath)` gate.
    pub fn macro_file_exists(&self) -> bool {
        !self.path.is_empty() && Path::new(&self.path).is_file()
    }
}

/// Persisted launcher state — the `Hotkey{n}*` registry values plus
/// `StartLauncherMinimized`, as one JSON document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
                        let store = LauncherStore {
                            entries: rows
                                .into_iter()
                                .take(MAX_LAUNCHER_ENTRIES)
                                .map(|(vk, modifier, path, enabled)| HotkeyEntry {
                                    vk,
                                    modifier: modifier & 0xF,
                                    path: migrated_entry_path(path),
                                    enabled,
                                    ..HotkeyEntry::default()
                                })
                                .collect(),
                            start_minimized: minimized.unwrap_or_else(default_start_minimized),
                            ..LauncherStore::default()
                        };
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
        match openrecorder_engine::read_store_text(path) {
            Ok(text) => parse_store_lenient(&text),
            Err(_) => LauncherStore::default(),
        }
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
        self.save_store()?;
        // `SaveHotkeysToRegistry` runs on every exit — keep the HKCU
        // `Hotkey{n}*` values in sync so the specified behaviour launcher sees the
        // same bindings (no-op off Windows).
        openrecorder_engine::settings_store::export_windows_launcher_hotkeys(
            &self
                .entries
                .iter()
                .map(|e| (e.vk, e.modifier, e.path.clone(), e.enabled))
                .collect::<Vec<_>>(),
        );
        Ok(())
    }

    /// JSON store + `StartLauncherMinimized` export only — the
    /// SettingsForm OK path. The `Settings` setter writes
    /// `StartLauncherMinimized` (same HKCU key) immediately, but
    /// `Hotkey{n}*` values are only written by `SaveHotkeysToRegistry`
    /// on `FormClosing`, so the hotkey export is deferred to
    /// [`Self::save`] (no-op off Windows either way).
    pub fn save_store(&self) -> io::Result<()> {
        match launcher_path() {
            Some(path) => {
                self.save_to(&path)?;
                // Same HKCU key also carries `StartLauncherMinimized` —
                // the specified behaviour writes it on settings confirm; we persist
                // on every save like the hotkeys (no-op off Windows).
                openrecorder_engine::settings_store::export_windows_launcher_minimized(
                    self.start_minimized,
                );
                Ok(())
            }
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no platform config directory",
            )),
        }
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        openrecorder_engine::preserve_corrupt_store(path, openrecorder_engine::StoreShape::Object);
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        openrecorder_engine::write_json_atomic(path, &json)
    }
}

/// Pin a pre-existing relative entry path to the cwd that can
/// resolve it right now. Entries persisted before commit-time
/// absolutizing (or hand-edited / imported) replay against whatever
/// cwd the next launcher process starts in, so a relative spelling
/// silently fails the replay file-exists gate — or resolves to a
/// same-named file elsewhere. Only a relative path that is a real
/// file under THIS cwd is absolutized (lexically, same spelling);
/// unresolvable relative, absolute, URL and empty spellings keep
/// their exact form — no guessing, no deletion. Load does not
/// rewrite the store; the pinned spelling persists through the
/// existing save-on-close.
fn migrated_entry_path(path: String) -> String {
    let p = Path::new(&path);
    if path.is_empty() || p.is_absolute() || !p.is_file() {
        return path;
    }
    match std::path::absolute(p) {
        Ok(abs) => match abs.to_str() {
            Some(s) => s.to_string(),
            None => path,
        },
        Err(_) => path,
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
///   * `Hotkeys` must be an array — each ELEMENT is probe-parsed as a
///     `HotkeyEntry` and malformed elements are dropped individually;
///   * `StartLauncherMinimized` survives a damaged `Hotkeys` array and
///     vice versa;
///   * unknown keys are ignored, exactly as serde did.
fn parse_store_lenient(text: &str) -> LauncherStore {
    let Some(serde_json::Value::Object(map)) = openrecorder_engine::parse_store_value(text) else {
        return LauncherStore::default();
    };
    let mut store = LauncherStore::default();
    for (key, value) in map {
        match key.as_str() {
            "Hotkeys" => {
                if let serde_json::Value::Array(arr) = value {
                    // Stop once the cap is full (one extra probe tells
                    // truncation from an exactly-at-cap list): parsing
                    // every element of a pathological file — and then
                    // registering/cloning all of them — is the startup
                    // hang MAX_LAUNCHER_ENTRIES exists to prevent.
                    let mut entries: Vec<HotkeyEntry> = arr
                        .into_iter()
                        .filter_map(|v| serde_json::from_value::<HotkeyEntry>(v).ok())
                        // Mask garbage modifier bits (only Alt|Control|
                        // Shift|Win exist) so chord equality/display
                        // match what registration actually arms.
                        .map(|mut e| {
                            e.modifier &= 0xF;
                            e.path = migrated_entry_path(e.path);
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
                    store.entries = entries;
                }
                // Non-array `Hotkeys` -> field default (empty list),
                // same as serde's per-field `#[serde(default)]`.
            }
            "StartLauncherMinimized" => {
                if let Some(b) = value.as_bool() {
                    store.start_minimized = b;
                }
            }
            _ => {}
        }
    }
    store
}

/// `MainForm_Load`/`MainForm_Shown`: `Settings.StartMinimized &&
/// !_noMinimize`. `_noMinimize` is `commandLineArgs[1] == "nominimize"`
/// in C# — i.e. the FIRST real argument here (argv[0] is the exe).
pub fn starts_minimized(store: &LauncherStore, args: &[String]) -> bool {
    store.start_minimized && !nominimize_arg(args)
}

/// `args[1] == "nominimize"` (ordinal, case-sensitive — `==`).
pub fn nominimize_arg(args: &[String]) -> bool {
    args.first().map(String::as_str) == Some("nominimize")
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
            macro_path: e.path.clone().into(),
            enabled: e.enabled,
            selected: false,
            playing: Some(i) == playing,
        })
        .collect()
}

/// `ListViewSorter.Compare` — case-insensitive text compare on the
/// clicked column (`SubItems[column].Text`; column 0 is `item.Text`).
/// Returns negative/0/positive like `IComparer.Compare`.
#[cfg(test)]
fn compare_text(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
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
            compare_text(ea.path.as_str(), eb.path.as_str())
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
        assert_eq!(loaded.entries[0].path, "m0.mcr");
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
        });
        store.save_to(&path).unwrap();

        let loaded = LauncherStore::load_from(&path);
        assert_eq!(loaded.entries, store.entries);
        assert_eq!(loaded.entries[0].hotkey_display(), "Ctrl+Alt+X");
        assert!(!loaded.entries[1].enabled);
        let _ = fs::remove_dir_all(&dir);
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
        assert_eq!(loaded.entries[0].path, "a.mcr");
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
        assert_eq!(store.entries[0].path, "a.mcr");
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
    fn corrupt_entries_fields_fall_back_per_field() {
        // serde(default) on HotkeyEntry: a partial JSON object still loads.
        let e: HotkeyEntry = serde_json::from_str(r#"{"Key": 0, "Path": "x.mcr"}"#).unwrap();
        assert_eq!(e.vk, 0);
        assert_eq!(e.path, "x.mcr");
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
        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entries[0].vk, 88);
        assert_eq!(store.entries[0].modifier, 2);
        assert_eq!(store.entries[1].vk, 89);
        assert!(store.entries[1].enabled); // serde field default
        assert!(!store.start_minimized);

        // Damage confined to `Hotkeys` must not reset
        // `StartLauncherMinimized`, and vice versa.
        fs::write(&path, r#"{"Hotkeys": "oops", "StartLauncherMinimized": true}"#).unwrap();
        let store = LauncherStore::load_from(&path);
        assert!(store.entries.is_empty());
        assert!(store.start_minimized);
        fs::write(&path, r#"{"Hotkeys": [], "StartLauncherMinimized": "yes"}"#).unwrap();
        let store = LauncherStore::load_from(&path);
        assert!(store.entries.is_empty());
        assert!(store.start_minimized); // field default is true

        // Non-object top level still yields pure defaults.
        fs::write(&path, r#"["Hotkeys"]"#).unwrap();
        assert_eq!(LauncherStore::load_from(&path), LauncherStore::default());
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
            },
            HotkeyEntry {
                vk: 0x59,
                modifier: 0,
                path: "A.mcr".into(),
                enabled: true,
                registered: false,
            },
            HotkeyEntry {
                vk: 0x5A,
                modifier: MOD_CTRL,
                path: "c.mcr".into(),
                enabled: true,
                registered: false,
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
        assert_eq!(loaded.entries[3].path, "https://example.invalid/x.mcr");
        assert_eq!(loaded.entries[4].path, "");
        assert_eq!(on_disk_after_load, json, "load must not rewrite the store");
        assert_eq!(reloaded.entries, loaded.entries);
    }

    #[test]
    fn macro_file_exists_gate() {
        let mut e = entry();
        assert!(!e.macro_file_exists()); // path doesn't exist
        e.path = String::new();
        assert!(!e.macro_file_exists());
    }
}
