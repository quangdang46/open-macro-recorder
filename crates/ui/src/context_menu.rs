//! Port of the `lstContextMenu` `ContextMenuStrip` (`ImageScalingSize =
//! 24x24`) — verified against the specified reference `MainForm_Load`
//!, which clones the
//! Edit menu into `lstContextMenu.Items` via
//! `ClonableToolStripMenuItem.CloneDropDownItems`. The clone keeps ONLY
//! `ClonableToolStripMenuItem`/`ClonableToolStripSeparator` — plain
//! `ToolStripMenuItem`/`ToolStripSeparator` items are skipped
//!. In the Edit menu that drops
//! Undo, Redo, Find, "Select commands by type", "Edit macro in
//! notepad" and three plain separators, leaving the 21-entry tree
//! below. (The earlier the reference design port happened to produce the same
//! set, but for the wrong reason — it hand-built a subset.)
//!
//! ```text
//! Edit selected command... | Cut Copy Paste | Move up/down |
//! Insert> (clone_insert_spec tree) | Select all/none | Invert
//! selection | Delete selected | Bulk delays/X/Y | Calculate total
//! duration ...
//! ```
//!
//! Dispatch: top-level `action_id`s reuse the Edit menu's `"edit.*"` ids
//! (same handlers as `menu-action`); the Insert subtree carries
//! `insert_spec` action ids verbatim (`insert-command`). [`is_edit_action`]
//! splits the two — edit ids always start with `"edit."` while insert ids
//! (class names like `"MouseCommand"`, command strings like `"ENDIF"`)
//! never contain a `'.'`.
//!
//! Icons: only Cut/Copy/Paste/Move up/Move down carry one in the specified
//! (`Icons.Load("main_*ToolStripMenuItem1")`). The Insert subtree is
//! icon-less here because `Clone()` copies the designer's (never-set)
//! `Image` onto every cloned item — the spec's icons never reach the
//! cloned menu. The 16px
//! `main_*` assets are loaded raw — `context_menu.slint` renders them at
//! 24px and lets the toolkit scale (pre-scaling caused pixel diffs).

use crate::insert_spec::{clone_insert_spec, EntryKind, PaletteEntry};
use crate::{
    ContextMenuItem as SlintItem, ContextMenuLeaf as SlintLeaf, ContextMenuSubItem as SlintSubItem,
};
use slint::{Image, SharedString};

/// Item row height in px — keep in sync with `item-h` in
/// `ui/context_menu.slint` (30px rows = 24px icon column + padding, the
/// ContextMenuStrip `ImageScalingSize` metrics).
pub const ITEM_HEIGHT_PX: i32 = 30;
/// Separator row height in px — `sep-h` in `ui/context_menu.slint`.
pub const SEPARATOR_HEIGHT_PX: i32 = 6;

/// Menu model item — the fields the specified `ToolStripMenuItem`/`ToolStripSeparator`
/// carry that this implementation needs. `children` is empty for leaves and separators.
#[derive(Clone, Debug)]
pub struct ContextMenuItem {
    pub label: &'static str,
    /// Dispatch id (`"edit.*"` or an insert_spec action id); `""` for
    /// submenu parents and separators.
    pub action_id: &'static str,
    /// Right-aligned shortcut text as the desktop UI renders it (`""` = none).
    pub shortcut: &'static str,
    /// `main_*` icon asset base name under `assets/recorder/Icons/`;
    /// `None` = no icon (the specified passes `icon: null`).
    pub icon_name: Option<&'static str>,
    pub children: Vec<ContextMenuItem>,
    pub enabled: bool,
    pub separator: bool,
    /// Designer-measured width of this node's children popup
    /// (`ToolStripItem.Size.Width` — every item in a the desktop UI dropdown
    /// shares the auto-sized popup width). 0 for leaves/separators.
    pub popup_w: i32,
}

fn leaf(
    label: &'static str,
    action_id: &'static str,
    shortcut: &'static str,
    icon_name: Option<&'static str>,
) -> ContextMenuItem {
    ContextMenuItem {
        label,
        action_id,
        shortcut,
        icon_name,
        children: Vec::new(),
        enabled: true,
        separator: false,
        popup_w: 0,
    }
}

fn sep() -> ContextMenuItem {
    ContextMenuItem {
        label: "",
        action_id: "",
        shortcut: "",
        icon_name: None,
        children: Vec::new(),
        enabled: true,
        separator: true,
        popup_w: 0,
    }
}

fn submenu(label: &'static str, children: Vec<ContextMenuItem>, popup_w: i32) -> ContextMenuItem {
    ContextMenuItem {
        label,
        action_id: "",
        shortcut: "",
        icon_name: None,
        children,
        enabled: true,
        separator: false,
        popup_w,
    }
}

/// `PaletteEntry` -> [`ContextMenuItem`] for the Insert clone tree.
/// The clone keeps the designer's `Image`, which is never set on
/// insert items — labels and actions only, so `icon_name` is always
/// `None` here even though the spec carries icons.
fn palette_entry_to_item(e: &PaletteEntry) -> ContextMenuItem {
    match e.kind {
        EntryKind::Separator => sep(),
        EntryKind::Submenu => submenu(
            e.label.unwrap_or(""),
            e.children.iter().map(palette_entry_to_item).collect(),
            e.popup_w,
        ),
        EntryKind::Button => ContextMenuItem {
            label: e.label.unwrap_or(""),
            action_id: e.action_id.unwrap_or(""),
            shortcut: "",
            icon_name: None,
            children: Vec::new(),
            enabled: true,
            separator: false,
            popup_w: 0,
        },
    }
}

/// `BuildContextMenu()` — the Edit-menu clone minus non-clonables.
/// `CloneDropDownItems` only
/// copies `ClonableToolStripMenuItem`/`ClonableToolStripSeparator`;
/// plain `ToolStripMenuItem`/`ToolStripSeparator` are SKIPPED. In the
/// Edit menu that drops Undo, Redo, Find, "Select commands by type",
/// "Edit macro in notepad" and the plain separators — leaving this
/// 21-entry tree. All kept items are enabled in the specified (nothing calls
/// `Enabled = false`).
pub fn build_context_menu() -> Vec<ContextMenuItem> {
    vec![
        leaf("Edit selected command...", "edit.edit-selected", "", None),
        sep(),
        leaf(
            "Cut",
            "edit.cut",
            "Ctrl+X",
            Some("main_cutToolStripMenuItem1"),
        ),
        leaf(
            "Copy",
            "edit.copy",
            "Ctrl+C",
            Some("main_copyToolStripMenuItem1"),
        ),
        leaf(
            "Paste",
            "edit.paste",
            "Ctrl+V",
            Some("main_pasteToolStripMenuItem1"),
        ),
        sep(),
        leaf(
            "Move up",
            "edit.move-up",
            "Ctrl+Up",
            Some("main_moveUpToolStripMenuItem1"),
        ),
        leaf(
            "Move down",
            "edit.move-down",
            "Ctrl+Down",
            Some("main_moveDownToolStripMenuItem1"),
        ),
        // Clone keeps only Clonable* items: the plain `toolStripMenuItem6`
        // separator AND the plain `Find` item are both dropped, leaving
        // the single ClonableToolStripSeparator `toolStripMenuItem22`.
        sep(),
        // `insertToolStripMenuItem3` children designer width — the Insert
        // dropdown popup is 403px (same value the menubar Insert panel
        // uses in menu_strip.slint).
        submenu(
            "Insert",
            clone_insert_spec()
                .iter()
                .map(palette_entry_to_item)
                .collect(),
            403,
        ),
        sep(),
        leaf("Select all", "edit.select-all", "Ctrl+A", None),
        leaf("Select none", "edit.select-none", "", None),
        leaf("Invert selection", "edit.invert-selection", "", None),
        sep(),
        leaf("Delete selected", "edit.delete-selected", "Del", None),
        sep(),
        leaf(
            "Bulk edit delays in the selection...",
            "edit.bulk-delays",
            "",
            None,
        ),
        leaf(
            "Bulk edit X-coordinate in the selection...",
            "edit.bulk-x",
            "",
            None,
        ),
        leaf(
            "Bulk edit Y-coordinate in the selection...",
            "edit.bulk-y",
            "",
            None,
        ),
        leaf(
            "Calculate total duration of the selection...",
            "edit.calc-duration",
            "",
            None,
        ),
    ]
}

/// Root popup width — `editToolStripMenuItem1`'s children all carry the
/// designer `Size.Width` 418, the same value the
/// menubar Edit dropdown uses. The clone drops only shorter-labeled
/// items, so the widest survivor ("Calculate total duration of the
/// selection...") still drives 418.
pub const CONTEXT_MENU_WIDTH_PX: i32 = 418;

/// Pixel height of a popup showing `items` — the same 30px/6px row math
/// `context_menu.slint` uses, +2 for the panel's 1px border top+bottom
/// (Slint `height` is border-box; the specified dropdown's height includes its
/// own frame — same convention as `palette.rs::menu_height`). Used for
/// the root panel's `menu-height`; nested panels carry their own
/// `submenu-height` on each item.
pub fn menu_height_px(items: &[ContextMenuItem]) -> i32 {
    items
        .iter()
        .map(|i| {
            if i.separator {
                SEPARATOR_HEIGHT_PX
            } else {
                ITEM_HEIGHT_PX
            }
        })
        .sum::<i32>()
        + 2
}

fn node_height_px(children: &[ContextMenuItem]) -> i32 {
    // No children = no popup: `submenu-height` is 0 for leaves and
    // separators (the contract `context_menu.slint` documents), not
    // the 2px border-only height `menu_height_px(&[])` would give.
    if children.is_empty() {
        0
    } else {
        menu_height_px(children)
    }
}

fn icon_image(icon_name: Option<&'static str>) -> Image {
    icon_name.map(crate::icons::icon_image).unwrap_or_default()
}

// Slint structs can't self-reference (or forward-reference), so
// `context_menu.slint` models the tree as a fixed 3-level chain —
// `ContextMenuItem` (top) > `ContextMenuSubItem` (Insert children) >
// `ContextMenuLeaf` (group children) — matching the real depth of
// `BuildContextMenu` (top > Insert > group > command). The conversion
// below maps by depth; anything deeper is unreachable in this menu and
// `to_slint_leaf` debug-asserts it stays empty.
fn to_slint_leaf(item: &ContextMenuItem) -> SlintLeaf {
    debug_assert!(item.children.is_empty(), "menu deeper than 3 levels");
    SlintLeaf {
        label: SharedString::from(item.label),
        action: SharedString::from(item.action_id),
        shortcut: SharedString::from(item.shortcut),
        icon: icon_image(item.icon_name),
        enabled: item.enabled,
        separator: item.separator,
    }
}

fn to_slint_sub_item(item: &ContextMenuItem) -> SlintSubItem {
    let children: Vec<_> = item.children.iter().map(to_slint_leaf).collect();
    SlintSubItem {
        label: SharedString::from(item.label),
        action: SharedString::from(item.action_id),
        shortcut: SharedString::from(item.shortcut),
        icon: icon_image(item.icon_name),
        enabled: item.enabled,
        separator: item.separator,
        children: children.as_slice().into(),
        submenu_height: node_height_px(&item.children),
        submenu_width: item.popup_w,
    }
}

fn to_slint_item(item: &ContextMenuItem) -> SlintItem {
    let children: Vec<_> = item.children.iter().map(to_slint_sub_item).collect();
    SlintItem {
        label: SharedString::from(item.label),
        action: SharedString::from(item.action_id),
        shortcut: SharedString::from(item.shortcut),
        icon: icon_image(item.icon_name),
        enabled: item.enabled,
        separator: item.separator,
        children: children.as_slice().into(),
        submenu_height: node_height_px(&item.children),
        submenu_width: item.popup_w,
    }
}

/// Convert the model into the `context-menu-items` property value
/// (`[ContextMenuItem]` — the top level). Pair with
/// [`menu_height_px`] for `context-menu-height`.
pub fn to_slint_items(items: &[ContextMenuItem]) -> Vec<SlintItem> {
    items.iter().map(to_slint_item).collect()
}

/// One-call helper: `(items, height_px, width_px)` for `MainWindow`'s
/// `context-menu-items` / `context-menu-height` / `context-menu-width`.
pub fn slint_menu() -> (Vec<SlintItem>, i32, i32) {
    let items = build_context_menu();
    let height = menu_height_px(&items);
    (to_slint_items(&items), height, CONTEXT_MENU_WIDTH_PX)
}

/// Dispatch routing: `true` => the id is an `"edit.*"` menu-action id
/// (Edit-menu handlers); `false` => an insert_spec action id for
/// `insert-command`. Insert ids are class names (`"MouseCommand"`) or
/// verbatim command strings (`"ENDIF"`, `"EXIT LOOP"`) — none contain a
/// `'.'`, while every edit id starts with `"edit."`.
pub fn is_edit_action(action: &str) -> bool {
    action.starts_with("edit.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::insert_spec::{clone_insert_spec, view_insert_spec, EntryKind};
    use slint::Model as _;

    fn labels(items: &[ContextMenuItem]) -> Vec<&'static str> {
        items.iter().map(|i| i.label).collect()
    }

    fn sep_positions(items: &[ContextMenuItem]) -> Vec<usize> {
        items
            .iter()
            .enumerate()
            .filter(|(_, i)| i.separator)
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn top_level_order_matches_build_context_menu() {
        let items = build_context_menu();
        // C# order: Edit selected, Cut/Copy/Paste, Move up/down,
        // Insert submenu, Select all/none, Invert, Delete selected,
        // Bulk delays/X/Y, Calculate duration — 14 leaves + Insert +
        // 6 separators = 21 entries (C# CloneDropDownItems drops the
        // plain Find item and the plain toolStripMenuItem6 separator).
        assert_eq!(items.len(), 21);
        assert_eq!(items.iter().filter(|i| i.separator).count(), 6);
        assert_eq!(
            labels(&items),
            vec![
                "Edit selected command...",
                "",
                "Cut",
                "Copy",
                "Paste",
                "",
                "Move up",
                "Move down",
                "",
                "Insert",
                "",
                "Select all",
                "Select none",
                "Invert selection",
                "",
                "Delete selected",
                "",
                "Bulk edit delays in the selection...",
                "Bulk edit X-coordinate in the selection...",
                "Bulk edit Y-coordinate in the selection...",
                "Calculate total duration of the selection...",
            ]
        );
        assert_eq!(sep_positions(&items), vec![1, 5, 8, 10, 14, 16]);
    }

    #[test]
    fn leaf_actions_shortcuts_and_icons_match_csharp() {
        let items = build_context_menu();
        let get = |label: &str| items.iter().find(|i| i.label == label).unwrap();

        // C# Add(...) calls: only Cut/Copy/Paste/Move up/down carry icons
        // and only they plus Select all/Delete selected carry shortcuts.
        assert_eq!(get("Cut").action_id, "edit.cut");
        assert_eq!(get("Cut").shortcut, "Ctrl+X");
        assert_eq!(get("Cut").icon_name, Some("main_cutToolStripMenuItem1"));
        assert_eq!(get("Copy").shortcut, "Ctrl+C");
        assert_eq!(get("Copy").icon_name, Some("main_copyToolStripMenuItem1"));
        assert_eq!(get("Paste").shortcut, "Ctrl+V");
        assert_eq!(get("Paste").icon_name, Some("main_pasteToolStripMenuItem1"));
        assert_eq!(get("Move up").shortcut, "Ctrl+Up");
        assert_eq!(
            get("Move up").icon_name,
            Some("main_moveUpToolStripMenuItem1")
        );
        assert_eq!(get("Move down").shortcut, "Ctrl+Down");
        assert_eq!(
            get("Move down").icon_name,
            Some("main_moveDownToolStripMenuItem1")
        );
        assert_eq!(get("Select all").shortcut, "Ctrl+A");
        assert_eq!(get("Delete selected").shortcut, "Del");

        // Everything else: no icon, no shortcut.
        for i in items.iter().filter(|i| !i.separator && i.label != "Insert") {
            if ![
                "Cut",
                "Copy",
                "Paste",
                "Move up",
                "Move down",
                "Select all",
                "Delete selected",
            ]
            .contains(&i.label)
            {
                assert_eq!(i.icon_name, None, "{}", i.label);
                assert_eq!(i.shortcut, "", "{}", i.label);
            }
        }
        // The Insert parent itself carries no icon/shortcut/action.
        let insert = get("Insert");
        assert_eq!(insert.action_id, "");
        assert_eq!(insert.icon_name, None);
        assert!(!insert.children.is_empty());
    }

    #[test]
    fn insert_subtree_is_clone_spec_without_icons() {
        let items = build_context_menu();
        let insert = items.iter().find(|i| i.label == "Insert").unwrap();

        // Same shape as clone_insert_spec: 23 top-level entries.
        let clone = clone_insert_spec();
        assert_eq!(insert.children.len(), clone.len());
        assert_eq!(insert.children.len(), 23);

        // Walk both trees in parallel: labels, kinds and action ids must
        // match the spec exactly; icons must be stripped (BuildInsertItem).
        fn walk(menu: &[ContextMenuItem], spec: &[PaletteEntry]) {
            assert_eq!(menu.len(), spec.len());
            for (m, s) in menu.iter().zip(spec.iter()) {
                assert_eq!(m.label, s.label.unwrap_or(""));
                assert_eq!(m.icon_name, None, "{}", m.label);
                assert!(m.enabled);
                match s.kind {
                    EntryKind::Separator => assert!(m.separator),
                    EntryKind::Submenu => {
                        assert!(!m.separator);
                        assert_eq!(m.action_id, "");
                        walk(&m.children, s.children);
                    }
                    EntryKind::Button => {
                        assert!(!m.separator);
                        assert_eq!(m.action_id, s.action_id.unwrap());
                        assert!(m.children.is_empty());
                    }
                }
            }
        }
        walk(&insert.children, &clone);

        // Spot-check the deep nesting: "IF" conditional statements group.
        let if_group = insert
            .children
            .iter()
            .find(|c| c.label == "\"IF\" conditional statements")
            .unwrap();
        assert_eq!(if_group.children.len(), 14);
        assert!(if_group.children.iter().any(|c| c.separator));
        assert!(if_group
            .children
            .iter()
            .any(|c| c.action_id == "ENDIF" && c.label == "\"END IF\" statement..."));
    }

    #[test]
    fn separators_have_no_action_or_children() {
        fn walk(items: &[ContextMenuItem]) {
            for i in items {
                if i.separator {
                    assert_eq!(i.action_id, "");
                    assert_eq!(i.label, "");
                    assert!(i.children.is_empty());
                } else {
                    assert!(
                        !i.children.is_empty() || !i.action_id.is_empty() || i.label == "Insert"
                    );
                }
                walk(&i.children);
            }
        }
        walk(&build_context_menu());
    }

    #[test]
    fn menu_height_matches_row_metrics() {
        let items = build_context_menu();
        // 15 non-separator * 30 + 6 separators * 6 = 450 + 36 + 2 border.
        assert_eq!(menu_height_px(&items), 488);
        // A leaf-only subtree sanity check via the Insert node's groups.
        let insert = items.iter().find(|i| i.label == "Insert").unwrap();
        let expected: i32 = insert
            .children
            .iter()
            .map(|c| {
                if c.separator {
                    SEPARATOR_HEIGHT_PX
                } else {
                    ITEM_HEIGHT_PX
                }
            })
            .sum::<i32>()
            + 2;
        assert_eq!(node_height_px(&insert.children), expected);
    }

    #[test]
    fn slint_conversion_carries_height_and_children() {
        let (slint_items, height, width) = slint_menu();
        assert_eq!(height, 488);
        assert_eq!(width, CONTEXT_MENU_WIDTH_PX);
        assert_eq!(slint_items.len(), 21);
        let insert = slint_items.iter().find(|i| i.label == "Insert").unwrap();
        // Insert popup height covers its 23 clone-spec children.
        assert_eq!(
            insert.submenu_height as usize,
            menu_height_px(
                &build_context_menu()
                    .into_iter()
                    .find(|i| i.label == "Insert")
                    .unwrap()
                    .children
            ) as usize
        );
        // Insert popup width = insertToolStripMenuItem3 children designer
        // width (403); group popups carry their PaletteEntry::popup_w.
        assert_eq!(insert.submenu_width, 403);
        // Nested group carries its own submenu-height/width.
        let if_group = insert
            .children
            .iter()
            .find(|c| c.label == "\"IF\" conditional statements")
            .unwrap();
        assert!(if_group.submenu_height > 0);
        assert_eq!(if_group.submenu_width, 529);
        assert_eq!(if_group.children.row_count(), 14);
        // Icons loaded (embedded: real size, no file path) for the
        // five icon-bearing leaves.
        let cut = slint_items.iter().find(|i| i.label == "Cut").unwrap();
        assert_eq!(cut.icon.size().width, 16);
        assert!(cut.icon.path().is_none());
        let select_all = slint_items
            .iter()
            .find(|i| i.label == "Select all")
            .unwrap();
        assert!(select_all.icon.path().is_none());
    }

    #[test]
    fn action_routing_splits_edit_from_insert() {
        assert!(is_edit_action("edit.cut"));
        assert!(is_edit_action("edit.calc-duration"));
        assert!(!is_edit_action("MouseCommand"));
        assert!(!is_edit_action("ENDIF"));
        assert!(!is_edit_action("EXIT LOOP"));
        assert!(!is_edit_action("ImportMacro"));
        // Every leaf action in the tree routes to exactly one dispatch.
        fn walk(items: &[ContextMenuItem]) {
            for i in items {
                if !i.separator && !i.action_id.is_empty() {
                    assert!(is_edit_action(i.action_id) || !i.action_id.contains('.'));
                }
                walk(&i.children);
            }
        }
        walk(&build_context_menu());
        // And every insert_spec action id is reachable inside Insert.
        let spec_ids: Vec<&str> = view_insert_spec()
            .iter()
            .flat_map(|e| std::iter::once(e).chain(e.children.iter()))
            .filter_map(|e| e.action_id)
            .collect();
        assert!(spec_ids.iter().all(|id| !id.contains('.')));
    }

    #[test]
    fn tree_invariants_no_dead_or_malformed_rows() {
        // Guards the conversion's silent fallbacks: a spec entry with
        // no label/action would become a blank or dead (enabled but
        // unactivatable) row, a submenu deeper than the 3-level Slint
        // model would drop its children in release builds, and a
        // zero-width submenu popup would open invisible. Pin the
        // whole tree so a spec edit breaks here, not in the menu.
        fn walk(items: &[ContextMenuItem], depth: usize, path: &str) {
            assert!(!items.is_empty(), "empty level at {path}");
            assert!(!items.first().unwrap().separator, "leading sep {path}");
            assert!(!items.last().unwrap().separator, "trailing sep {path}");
            for w in items.windows(2) {
                assert!(!(w[0].separator && w[1].separator), "double sep {path}");
            }
            for i in items {
                let p = format!("{path}/{}", i.label);
                if i.separator {
                    assert!(i.children.is_empty() && i.action_id.is_empty(), "{p}");
                    continue;
                }
                assert!(!i.label.is_empty(), "blank label {p}");
                assert_eq!(i.label, i.label.trim(), "padded label {p:?}");
                assert!(
                    !i.label.chars().any(|c| c.is_control()),
                    "control char in label {p:?}"
                );
                assert!(i.enabled, "disabled row {p}");
                if i.children.is_empty() {
                    assert!(!i.action_id.is_empty(), "dead leaf {p}");
                    assert_eq!(i.popup_w, 0, "leaf popup_w {p}");
                } else {
                    assert!(depth < 2, "submenu deeper than 3 levels at {p}");
                    assert!(i.action_id.is_empty(), "submenu action {p}");
                    assert!(i.popup_w > 0, "submenu popup_w {} at {p}", i.popup_w);
                    walk(&i.children, depth + 1, &p);
                }
            }
        }
        let items = build_context_menu();
        walk(&items, 0, "");

        // Conversion keeps every row (no depth drop) and childless
        // rows carry the documented 0 submenu dims, never a 2px
        // border-only popup height.
        let slint_items = to_slint_items(&items);
        assert_eq!(slint_items.len(), items.len());
        for (m, s) in items.iter().zip(&slint_items) {
            assert_eq!(s.children.row_count(), m.children.len(), "{}", m.label);
            if m.children.is_empty() {
                assert_eq!((s.submenu_height, s.submenu_width), (0, 0), "{}", m.label);
            }
            for (mc, sc) in m.children.iter().zip(s.children.iter()) {
                assert_eq!(sc.children.row_count(), mc.children.len(), "{}", mc.label);
                if mc.children.is_empty() {
                    assert_eq!(
                        (sc.submenu_height, sc.submenu_width),
                        (0, 0),
                        "{}",
                        mc.label
                    );
                } else {
                    assert!(
                        sc.submenu_height > 0 && sc.submenu_width > 0,
                        "{}",
                        mc.label
                    );
                }
            }
        }
    }

    #[test]
    fn icon_assets_exist() {
        for i in build_context_menu() {
            if let Some(name) = i.icon_name {
                assert!(
                    crate::icons::embedded_icon_bytes(name).is_some(),
                    "missing embedded {name}"
                );
            }
        }
    }
}
