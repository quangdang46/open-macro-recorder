//! Declarative Insert palette spec — a implementation of
//! `MainForm.GetViewInsertSpec` / `GetCloneInsertSpec`
//!.
//!
//! This is the SINGLE source tree reused by:
//! - the left palette rail (`ui/palette_rail.slint`),
//! - the top `Insert` menu and `Edit > Insert` clone (`FillInsertMenu`),
//! - the right-click context menu (which uses the clone spec).
//!
//! The clone spec omits the `Image commands` group **and** the separator
//! immediately following it, the `"Run C# code" command...` entry and the
//! `Pause/Break` group — mirroring `GetCloneInsertSpec` exactly.
//!
//! `action_id` is the dispatch key for `InsertCommand(factory)`:
//! - command classes keep their C# type name (e.g. `"MouseCommand"`),
//! - commands built via `MacroCommand.CreateFromCommandString(...)`
//!   keep the verbatim command string (e.g. `"ENDIF"`, `"PAUSE PLAYBACK"`).
//!
//! `icon` is the `main_*` asset base name under `assets/recorder/Icons/`
//! (no `.png` suffix); `None` maps to the specified default `"icon00"`.

/// Palette entry kind, mirroring `PaletteEntry.Label == null` (separator),
/// `Children == null` (plain button) and dropdown parents.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntryKind {
    /// Plain image-only button (`ToolStripButton`, 57x28).
    Button,
    /// `ToolStripSeparator` (no label, no icon).
    Separator,
    /// `ToolStripDropDownButton` / `ToolStripMenuItem` with children.
    Submenu,
}

#[derive(Clone, Copy, Debug)]
pub struct PaletteEntry {
    pub kind: EntryKind,
    /// `None` only for separators.
    pub label: Option<&'static str>,
    /// `main_*` icon asset base name; `None` => C# default `icon00`.
    pub icon: Option<&'static str>,
    /// Tooltip text — rail `Text` surfaced via the desktop UI `AutoToolTip`
    /// (plus explicit `ToolTipText` where the designer set one);
    /// `None` => no tooltip.
    pub tip: Option<&'static str>,
    /// Dispatch key for the insert action (`None` for separators/submenus).
    pub action_id: Option<&'static str>,
    pub children: &'static [PaletteEntry],
    /// C# designer `Size.Width` of the dropdown's children — the desktop UI
    /// auto-sizes `ToolStripDropDownMenu` to the widest item, and the
    /// designer width is the measured content width. 0 => estimate.
    pub popup_w: i32,
    /// Rail `Text` when it differs from `tip` — `tip` carries the
    /// explicit `ToolTipText` override (Pause/Break: Text "PAUSE/BREAK"
    /// vs ToolTipText "PAUSE/BREAK commands"). The overflow popup lists
    /// the rail items themselves, so it must render THIS text.
    pub rail_text: Option<&'static str>,
}

const EMPTY: &[PaletteEntry] = &[];

const fn sep() -> PaletteEntry {
    PaletteEntry {
        kind: EntryKind::Separator,
        label: None,
        icon: None,
        tip: None,
        action_id: None,
        children: EMPTY,
        popup_w: 0,
        rail_text: None,
    }
}

const fn cmd(label: &'static str, action_id: &'static str, icon: &'static str) -> PaletteEntry {
    PaletteEntry {
        kind: EntryKind::Button,
        label: Some(label),
        icon: Some(icon),
        tip: None,
        action_id: Some(action_id),
        children: EMPTY,
        popup_w: 0,
        rail_text: None,
    }
}

const fn cmd_tip(
    label: &'static str,
    action_id: &'static str,
    icon: &'static str,
    tip: &'static str,
) -> PaletteEntry {
    PaletteEntry {
        kind: EntryKind::Button,
        label: Some(label),
        icon: Some(icon),
        tip: Some(tip),
        action_id: Some(action_id),
        children: EMPTY,
        popup_w: 0,
        rail_text: None,
    }
}

const fn menu_tip(
    label: &'static str,
    icon: &'static str,
    tip: &'static str,
    children: &'static [PaletteEntry],
    popup_w: i32,
) -> PaletteEntry {
    PaletteEntry {
        kind: EntryKind::Submenu,
        label: Some(label),
        icon: Some(icon),
        tip: Some(tip),
        action_id: None,
        children,
        popup_w,
        rail_text: None,
    }
}

/// `menu_tip` variant carrying an explicit rail `Text` — only
/// Pause/Break needs it (`Text = "PAUSE/BREAK"` vs `ToolTipText =
/// "PAUSE/BREAK commands"`, the specification).
const fn menu_tip_rail(
    label: &'static str,
    icon: &'static str,
    tip: &'static str,
    rail_text: &'static str,
    children: &'static [PaletteEntry],
    popup_w: i32,
) -> PaletteEntry {
    PaletteEntry {
        kind: EntryKind::Submenu,
        label: Some(label),
        icon: Some(icon),
        tip: Some(tip),
        action_id: None,
        children,
        popup_w,
        rail_text: Some(rail_text),
    }
}

// "Delay commands" group (IconForLabel => main_delayToolStripDropDownButton2)
static DELAY_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Delay\" command...",
        "DelayCommand",
        "main_delayToolStripDropDownButton2",
    ),
    cmd(
        "\"Wait for window\" command...",
        "WaitForWindowCommand",
        "main_delayToolStripDropDownButton2",
    ),
    cmd(
        "\"Wait for user input\" command...",
        "WaitForUserCommand",
        "main_delayToolStripDropDownButton2",
    ),
    cmd(
        "\"Wait for process\" command...",
        "WaitForProcessCommand",
        "main_delayToolStripDropDownButton2",
    ),
    cmd(
        "\"Wait while cursor is hourglass\" command...",
        "WaitForCursorCommand",
        "main_delayToolStripDropDownButton2",
    ),
];

// "File commands" group
static FILE_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Open file/program\" command...",
        "FileOpenCommand",
        "main_fileToolStripDropDownButton2",
    ),
    cmd(
        "\"Copy file\" command...",
        "CopyFileCommand",
        "main_fileToolStripDropDownButton2",
    ),
    cmd(
        "\"Delete file\" command...",
        "DeleteFileCommand",
        "main_fileToolStripDropDownButton2",
    ),
    cmd(
        "\"IF file exists\" command...",
        "IfFileExistsCommand",
        "main_fileToolStripDropDownButton2",
    ),
];

// "Window commands" group — note the verbatim 4-dot label on "IF Window exists".
static WINDOW_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Close window\" command...",
        "CloseWindowCommand",
        "main_windowTtoolStripDropDownButton2",
    ),
    cmd(
        "\"Switch to window\" command...",
        "SwitchToWindowCommand",
        "main_windowTtoolStripDropDownButton2",
    ),
    cmd(
        "\"Wait for window\" command...",
        "WaitForWindowCommand",
        "main_windowTtoolStripDropDownButton2",
    ),
    cmd(
        "\"Move/Resize window\" command...",
        "MoveWindowCommand",
        "main_windowTtoolStripDropDownButton2",
    ),
    cmd(
        "\"IF Window exists\" command....",
        "IfWindowExistsCommand",
        "main_windowTtoolStripDropDownButton2",
    ),
    cmd(
        "\"IF Window in focus\" command...",
        "IfWindowInFocusCommand",
        "main_windowTtoolStripDropDownButton2",
    ),
];

// "Clipboard commands" group
static CLIPBOARD_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Clear clipboard\" command...",
        "ClearClipboardCommand",
        "main_clipboardToolStripDropDownButton2",
    ),
    cmd(
        "\"Set clipboard value\" command...",
        "SetClipboardCommand",
        "main_clipboardToolStripDropDownButton2",
    ),
    cmd(
        "\"Increment clipboard value\" command...",
        "IncrementClpbrdCommand",
        "main_clipboardToolStripDropDownButton2",
    ),
    cmd(
        "\"IF clipboard value equals\" command...",
        "IfClipboardCommand",
        "main_clipboardToolStripDropDownButton2",
    ),
    cmd(
        "\"Paste from clipboard\" command",
        "PasteCommand",
        "main_clipboardToolStripDropDownButton2",
    ),
];

// "\"Type text\" commands" group
static TYPETEXT_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Type text\" command...",
        "TypeTextCommand",
        "main_typeTextToolStripDropDownButton2",
    ),
    cmd(
        "\"Type system date\" command...",
        "TypeDateCommand",
        "main_typeTextToolStripDropDownButton2",
    ),
    cmd(
        "\"Type environment variable\" command...",
        "TypeEnvirVar",
        "main_typeTextToolStripDropDownButton2",
    ),
];

// "Pixel commands" group — note the verbatim 4-dot label on "IF Pixel Found".
static PIXEL_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Find pixel by color\" command...",
        "FindPixelCommand",
        "main_pixelCommandsToolStripButton1",
    ),
    cmd(
        "\"IF Pixel Color Equals\" command...",
        "IfPixelColorCommand",
        "main_pixelCommandsToolStripButton1",
    ),
    cmd(
        "\"IF Pixel Found\" command....",
        "IfPixelFoundCommand",
        "main_pixelCommandsToolStripButton1",
    ),
];

// "Image commands" group
static IMAGE_COMMANDS: &[PaletteEntry] = &[
    cmd(
        "\"Find image on the screen\" command...",
        "FindImageCommand",
        "main_findImageToolStripButton",
    ),
    cmd(
        "\"IF Image found\" command...",
        "IfImageCommand",
        "main_findImageToolStripButton",
    ),
];

// "\"IF\" conditional statements" group (10 commands, 2 separators,
// END IF and ELSE — 14 entries total).
static IF_STATEMENTS: &[PaletteEntry] = &[
    cmd(
        "\"IF file exists\" statement...",
        "IfFileExistsCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF text in Clipboard equals\" statement...",
        "IfClipboardCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Message\" statement...",
        "IfMessageCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Windows exists\" statement...",
        "IfWindowExistsCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Window in focus\" statement...",
        "IfWindowInFocusCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Process exists\" statement...",
        "IfProcessExistsCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Number of the current iteration equals\" statement...",
        "IfCurIterCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Pixel Color equals\" statement...",
        "IfPixelColorCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Pixel Found\" statement...",
        "IfPixelFoundCommand",
        "main_ifToolStripDropDownButton2",
    ),
    cmd(
        "\"IF Image found\" statement...",
        "IfImageCommand",
        "main_ifToolStripDropDownButton2",
    ),
    sep(),
    cmd(
        "\"END IF\" statement...",
        "ENDIF",
        "main_ifToolStripDropDownButton2",
    ),
    sep(),
    cmd(
        "\"ELSE\" statement...",
        "ELSE",
        "main_ifToolStripDropDownButton2",
    ),
];

// "\"REPEAT X TIMES\" statements" group
static REPEAT_STATEMENTS: &[PaletteEntry] = &[
    cmd(
        "\"REPEAT X TIMES\" statement",
        "RepeatCommand",
        "main_repeatToolStripDropDownButton3",
    ),
    cmd(
        "\"END REPEAT\" statement",
        "ENDREPEAT",
        "main_repeatToolStripDropDownButton3",
    ),
    sep(),
    cmd(
        "\"EXIT LOOP\" statement",
        "EXIT LOOP",
        "main_repeatToolStripDropDownButton3",
    ),
];

// PauseBreakMenu() — parent carries Tip "PAUSE/BREAK commands"; both children
// carry their verbatim tooltips.
static PAUSE_BREAK: &[PaletteEntry] = &[
    cmd_tip(
        "BREAKPOINT",
        "BREAKPOINT",
        "main_pauseBreakToolStripDropDownButton2",
        "\"BREAK\" command aborts playback",
    ),
    cmd_tip(
        "PAUSE",
        "PAUSE PLAYBACK",
        "main_pauseBreakToolStripDropDownButton2",
        "\"PAUSE\" command pauses playback until resumed",
    ),
];

/// `GetViewInsertSpec()` — the full 27-entry top-level tree
/// (22 non-separator entries) used by the palette rail and Insert menu.
pub fn view_insert_spec() -> &'static [PaletteEntry] {
    static SPEC: &[PaletteEntry] = &[
        cmd_tip(
            "Mouse command...",
            "MouseCommand",
            "main_toolStripButton9",
            "Insert mouse command",
        ),
        cmd_tip(
            "Keyboard command...",
            "KeyboardCommand",
            "main_toolStripButton6",
            "Insert keyboard command",
        ),
        sep(),
        menu_tip(
            "Delay commands",
            "main_delayToolStripDropDownButton2",
            "Delay commands...",
            DELAY_COMMANDS,
            442,
        ),
        menu_tip(
            "File commands",
            "main_fileToolStripDropDownButton2",
            "File commands...",
            FILE_COMMANDS,
            358,
        ),
        menu_tip(
            "Window commands",
            "main_windowTtoolStripDropDownButton2",
            "\"Windows' commands...",
            WINDOW_COMMANDS,
            376,
        ),
        menu_tip(
            "Clipboard commands",
            "main_clipboardToolStripDropDownButton2",
            "\"Clipboard\" command...",
            CLIPBOARD_COMMANDS,
            414,
        ),
        menu_tip(
            "\"Type text\" commands",
            "main_typeTextToolStripDropDownButton2",
            "\"Type text\" command...",
            TYPETEXT_COMMANDS,
            417,
        ),
        menu_tip(
            "Pixel commands",
            "main_pixelCommandsToolStripButton1",
            "\"Find pixel by color\" command...",
            PIXEL_COMMANDS,
            367,
        ),
        menu_tip(
            "Image commands",
            "main_findImageToolStripButton",
            "\"Find image on the screen\" command",
            IMAGE_COMMANDS,
            408,
        ),
        sep(),
        cmd_tip(
            "\"Shutdown/Reboot/Logoff\" command",
            "ShutdownCommand",
            "main_shutdownToolStripButton2",
            "\"Shutdown\" command...",
        ),
        cmd_tip(
            "\"Connect to Dial-up/VPN\" command...",
            "RASCommand",
            "main_rasToolStripButton3",
            "\"Connect to Dialup/VPN\" command...",
        ),
        cmd_tip(
            "\"Message box\" command...",
            "MessageBoxCommand",
            "main_messageBoxToolStripButton4",
            "\"Message-box\" command",
        ),
        cmd_tip(
            "\"Launch website\" command...",
            "URLCommand",
            "main_openWebsiteToolStripButton5",
            "\"Open Website\" command...",
        ),
        cmd_tip(
            "\"Play another macro\" command...",
            "PlayMacroCommand",
            "main_toolStripButton7",
            "\"Play another macro\" command...",
        ),
        cmd_tip(
            "\"Run C# code\" command...",
            "RunCSharpCommand",
            "main_runCSharpToolStripButton",
            "\"Run C# code\" command.",
        ),
        sep(),
        menu_tip(
            "\"IF\" conditional statements",
            "main_ifToolStripDropDownButton2",
            "\"IF\" command...",
            IF_STATEMENTS,
            529,
        ),
        menu_tip(
            "\"REPEAT X TIMES\" statements",
            "main_repeatToolStripDropDownButton3",
            "\"REPEAT X TIMES\" command...",
            REPEAT_STATEMENTS,
            324,
        ),
        sep(),
        cmd_tip(
            "LABEL...",
            "LabelCommand",
            "main_labelToolStripButton1",
            "\"Label\" command...",
        ),
        cmd_tip(
            "GOTO statement...",
            "GotoCommand",
            "main_gotoToolStripButton3",
            "\"Goto\" command...",
        ),
        menu_tip_rail(
            "Pause/Break",
            "main_pauseBreakToolStripDropDownButton2",
            "PAUSE/BREAK commands",
            "PAUSE/BREAK",
            PAUSE_BREAK,
            200,
        ),
        cmd_tip(
            "COMMENT...",
            "CommentCommand",
            "main_commantToolStripButton4",
            "Insert a \"Comment\"...",
        ),
        sep(),
        cmd_tip(
            "Import a saved macro...",
            "ImportMacro",
            "main_importMacroToolStripButton5",
            "Import a saved macro...",
        ),
    ];
    SPEC
}

/// `GetCloneInsertSpec()` — Edit > Insert clone / context menu variant.
///
/// Faithfully mirrors the specified iterator, including its lookahead: the
/// separator *immediately* after `Image commands` is dropped, but a
/// hypothetical non-separator there would be kept. `"Run C# code"` and
/// `"Pause/Break"` are skipped by label.
pub fn clone_insert_spec() -> Vec<PaletteEntry> {
    let mut out = Vec::new();
    let mut skip_next_sep = false;
    for e in view_insert_spec() {
        if e.label == Some("Image commands") {
            skip_next_sep = true;
            continue;
        }
        if skip_next_sep {
            skip_next_sep = false;
            if e.kind == EntryKind::Separator {
                continue;
            }
        }
        if matches!(e.label, Some("\"Run C# code\" command..." | "Pause/Break")) {
            continue;
        }
        out.push(*e);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_spec_counts_match_csharp() {
        let spec = view_insert_spec();
        // 27 top-level entries, of which 22 are non-separator
        // (the "22 palette entries" of the bead spec).
        assert_eq!(spec.len(), 27);
        assert_eq!(
            spec.iter()
                .filter(|e| e.kind != EntryKind::Separator)
                .count(),
            22
        );
        let group_sizes: Vec<usize> = spec
            .iter()
            .filter(|e| e.kind == EntryKind::Submenu)
            .map(|e| e.children.len())
            .collect();
        assert_eq!(group_sizes, vec![5, 4, 6, 5, 3, 3, 2, 14, 4, 2]);
    }

    #[test]
    fn clone_spec_omissions() {
        let clone = clone_insert_spec();
        let labels: Vec<&str> = clone.iter().filter_map(|e| e.label).collect();
        assert!(!labels.contains(&"Image commands"));
        assert!(!labels.contains(&"\"Run C# code\" command..."));
        assert!(!labels.contains(&"Pause/Break"));
        // The separator after "Image commands" is gone: Pixel commands is now
        // followed directly by "Shutdown/Reboot/Logoff".
        let pixel = labels.iter().position(|l| *l == "Pixel commands").unwrap();
        assert_eq!(labels[pixel + 1], "\"Shutdown/Reboot/Logoff\" command");
        // 27 - 3 entries - 1 separator = 23.
        assert_eq!(clone.len(), 23);
    }

    #[test]
    fn verbatim_labels_and_tips() {
        let spec = view_insert_spec();
        let window = spec
            .iter()
            .find(|e| e.label == Some("Window commands"))
            .unwrap();
        assert!(window
            .children
            .iter()
            .any(|c| c.label == Some("\"IF Window exists\" command....")));
        let pixel = spec
            .iter()
            .find(|e| e.label == Some("Pixel commands"))
            .unwrap();
        assert!(pixel
            .children
            .iter()
            .any(|c| c.label == Some("\"IF Pixel Found\" command....")));
        let pause_break = spec
            .iter()
            .find(|e| e.label == Some("Pause/Break"))
            .unwrap();
        assert_eq!(pause_break.tip, Some("PAUSE/BREAK commands"));
        assert_eq!(
            pause_break.children[0].tip,
            Some("\"BREAK\" command aborts playback")
        );
        assert_eq!(
            pause_break.children[1].tip,
            Some("\"PAUSE\" command pauses playback until resumed")
        );
    }

    #[test]
    fn action_ids_cover_every_command_entry() {
        fn walk(entries: &[PaletteEntry]) {
            for e in entries {
                match e.kind {
                    EntryKind::Separator => assert!(e.action_id.is_none()),
                    EntryKind::Submenu => assert!(e.action_id.is_none()),
                    EntryKind::Button => assert!(e.action_id.is_some(), "{:?}", e.label),
                }
                walk(e.children);
            }
        }
        walk(view_insert_spec());
    }

    fn collect_action_ids(entries: &[PaletteEntry], out: &mut Vec<&'static str>) {
        for e in entries {
            if let Some(id) = e.action_id {
                out.push(id);
            }
            collect_action_ids(e.children, out);
        }
    }

    #[test]
    fn insert_action_id_coverage_and_duplicates() {
        // 57 insert buttons reach 49 distinct dispatch ids: the 48
        // insertable commands plus `ImportMacro` (a file picker, not a
        // command). Exactly eight ids are reachable from two groups
        // each (the topical group and the IF/Delay cross-listing);
        // every other id appears once, so no command is silently
        // dropped from — or duplicated into — the palette.
        let mut ids = Vec::new();
        collect_action_ids(view_insert_spec(), &mut ids);
        assert_eq!(ids.len(), 57);
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 49);
        let mut duplicated: Vec<&str> = sorted
            .iter()
            .copied()
            .filter(|id| ids.iter().filter(|other| **other == *id).count() == 2)
            .collect();
        duplicated.sort_unstable();
        assert_eq!(
            duplicated,
            vec![
                "IfClipboardCommand",
                "IfFileExistsCommand",
                "IfImageCommand",
                "IfPixelColorCommand",
                "IfPixelFoundCommand",
                "IfWindowExistsCommand",
                "IfWindowInFocusCommand",
                "WaitForWindowCommand",
            ]
        );
        // Dispatch routing treats any id containing '.' as an Edit-menu
        // action, so an insert id must never contain one; ids are also
        // never empty or padded (they are matched verbatim downstream).
        for id in &ids {
            assert!(!id.is_empty() && !id.contains('.'), "bad action id {id:?}");
            assert_eq!(id.trim(), *id, "padded action id {id:?}");
        }
    }

    #[test]
    fn entry_shape_invariants() {
        // Every entry kind carries exactly the fields its consumers
        // read: buttons dispatch and show an icon, submenus open a
        // non-empty popup of recorded width, separators are inert.
        // No level starts/ends with a separator or doubles one up —
        // that would render as a stray gap in the rail and menus.
        fn check_level(entries: &[PaletteEntry]) {
            assert!(!entries.is_empty());
            assert_ne!(entries.first().unwrap().kind, EntryKind::Separator);
            assert_ne!(entries.last().unwrap().kind, EntryKind::Separator);
            for pair in entries.windows(2) {
                assert!(
                    !(pair[0].kind == EntryKind::Separator && pair[1].kind == EntryKind::Separator),
                    "doubled separator"
                );
            }
            for e in entries {
                match e.kind {
                    EntryKind::Separator => {
                        assert!(e.label.is_none() && e.icon.is_none() && e.tip.is_none());
                        assert!(e.action_id.is_none() && e.children.is_empty());
                        assert_eq!(e.popup_w, 0);
                        assert!(e.rail_text.is_none());
                    }
                    EntryKind::Button => {
                        let label = e.label.expect("button label");
                        assert!(!label.is_empty() && label.trim() == label);
                        let icon = e.icon.expect("button icon");
                        assert!(!icon.is_empty() && !icon.ends_with(".png"));
                        assert!(!icon.contains('/') && !icon.contains('\\'));
                        assert!(e.action_id.is_some() && e.children.is_empty());
                        assert_eq!(e.popup_w, 0);
                    }
                    EntryKind::Submenu => {
                        let label = e.label.expect("submenu label");
                        assert!(!label.is_empty() && label.trim() == label);
                        assert!(e.icon.is_some() && e.tip.is_some());
                        assert!(e.action_id.is_none() && !e.children.is_empty());
                        assert!(e.popup_w > 0, "submenu {label:?} popup width");
                        check_level(e.children);
                    }
                }
            }
        }
        check_level(view_insert_spec());
        check_level(&clone_insert_spec());
        // Recorded dropdown widths, in top-level order — a silent edit
        // here clips (or pads) every group popup in rail and menus.
        let widths: Vec<i32> = view_insert_spec()
            .iter()
            .filter(|e| e.kind == EntryKind::Submenu)
            .map(|e| e.popup_w)
            .collect();
        assert_eq!(
            widths,
            vec![442, 358, 376, 414, 417, 367, 408, 529, 324, 200]
        );
        // Top-level entries all carry a rail tooltip; only Pause/Break
        // overrides the overflow-popup text.
        for e in view_insert_spec() {
            if e.kind != EntryKind::Separator {
                assert!(e.tip.is_some(), "missing tip for {:?}", e.label);
            }
            if e.label != Some("Pause/Break") {
                assert!(e.rail_text.is_none(), "stray rail_text on {:?}", e.label);
            }
        }
    }

    #[test]
    fn clone_spec_action_coverage() {
        // The clone drops five buttons (both Image commands, Run C#
        // code, BREAKPOINT, PAUSE) but only four distinct ids:
        // IF Image stays reachable through the IF group.
        let mut ids = Vec::new();
        collect_action_ids(&clone_insert_spec(), &mut ids);
        assert_eq!(ids.len(), 52);
        for gone in [
            "FindImageCommand",
            "RunCSharpCommand",
            "BREAKPOINT",
            "PAUSE PLAYBACK",
        ] {
            assert!(!ids.contains(&gone), "clone still offers {gone}");
        }
        assert!(ids.contains(&"IfImageCommand"));
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 45);
    }
}
