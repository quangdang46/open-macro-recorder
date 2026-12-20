//! Glue between [`crate::insert_spec`] and `ui/palette_rail.slint`.
//!
//! The Slint component consumes `PaletteEntry`/`PaletteChild` structs whose
//! field names mirror [`PaletteEntryRow`]/[`PaletteChildRow`] below — the
//! ui-shell bead maps these rows onto the generated Slint types (loading
//! `icon` via the embedded assets in [`crate::icons`]).
//!
//! Row heights must stay in sync with `palette_rail.slint`:
//! rail rows are 31px (buttons/submenus) / 6px (separators), popup items
//! are 30px / 6px (the desktop UI `ToolStripMenuItem.Size.Height = 30`,
//! `ToolStripSeparator.Size.Height = 6` — the specification designer).

use crate::insert_spec::{view_insert_spec, EntryKind, PaletteEntry};

/// Must match the `kind` ints in `ui/palette_rail.slint`.
pub const KIND_BUTTON: i32 = 0;
pub const KIND_SEPARATOR: i32 = 1;
pub const KIND_SUBMENU: i32 = 2;

// Row heights in px — keep in sync with palette_rail.slint.
// The C# rail is `LayoutStyle = (ToolStripLayoutStyle)2` = Table: items
// that don't fit the strip height are clipped, not scrolled or overflowed.
// Separators are `ToolStripSeparator.Size = (57, 6)` in toolStrip2.
// MainForm AutoScaleDimensions 9x20 gives ~0.667 runtime scale, but
// ToolStrip item heights are image-driven (24px ImageScalingSize is not
// autoscaled) -> reference pitch measures ~31px; the 60px rail width is a
// real Control.Width and does scale -> ~40px.
pub const RAIL_ROW_HEIGHT: i32 = 31;
pub const RAIL_SEPARATOR_HEIGHT: i32 = 6;
pub const MENU_ITEM_HEIGHT: i32 = 30;
pub const MENU_SEPARATOR_HEIGHT: i32 = 6;

/// Row model for the rail's `entries` property (one per top-level spec entry).
#[derive(Clone, Debug)]
pub struct PaletteEntryRow {
    pub kind: i32,
    /// Empty for separators.
    pub label: String,
    /// `main_*` icon asset base name (no `.png`); empty only for
    /// separators — buttons/submenus without an icon get `icon00`.
    pub icon_name: String,
    /// Verbatim tooltip text; empty => no tooltip.
    pub tip: String,
    /// Dispatch key for `insert-command`; empty for separators/submenus.
    pub action: String,
    /// Dropdown popup height in px (submenus only; see `menu_height`).
    pub menu_height: i32,
    /// Dropdown popup width in px — estimated from the longest child
    /// label (the desktop UI auto-sizes `ToolStripDropDownMenu` to content).
    pub menu_width: i32,
    /// Cumulative y-offset of this row's top edge within the rail column,
    /// in px — assigned by [`palette_rows`] for the `VerticalStackWithOverflow`
    /// fit test. Unused (0) for the clone/context-menu rows.
    pub top_offset: i32,
    /// Index into `view_insert_spec()` — lets an overflowed submenu map back
    /// to `palette-open-index` for the shared `PalettePopup`.
    pub spec_index: i32,
    /// Rail `Text` override when it differs from `tip` (Pause/Break);
    /// empty => the overflow popup falls back to `tip`, then `label`.
    pub rail_text: String,
    pub children: Vec<PaletteChildRow>,
}

/// Row model for dropdown children (`PaletteChild` in the .slint file).
#[derive(Clone, Debug)]
pub struct PaletteChildRow {
    /// 0 = item, 1 = separator.
    pub kind: i32,
    pub label: String,
    pub tip: String,
    pub action: String,
}

fn entry_kind(e: &PaletteEntry) -> i32 {
    match e.kind {
        EntryKind::Button => KIND_BUTTON,
        EntryKind::Separator => KIND_SEPARATOR,
        EntryKind::Submenu => KIND_SUBMENU,
    }
}

fn menu_height(children: &[PaletteEntry]) -> i32 {
    // +2 for the popup's 1px border top+bottom (border-box): the specified
    // dropdown's designer height includes its own frame, and the rail
    // popup must match the menu popup heights (`sub-h` in main_window).
    children
        .iter()
        .map(|c| {
            if c.kind == EntryKind::Separator {
                MENU_SEPARATOR_HEIGHT
            } else {
                MENU_ITEM_HEIGHT
            }
        })
        .sum::<i32>()
        + 2
}

/// Popup width: the specified `ToolStripDropDownMenu` auto-sizes to content and
/// every designer child carries the measured `Size.Width` — carried on
/// `PaletteEntry::popup_w` verbatim. The char-count estimate remains only
/// as a fallback for entries without a recorded width.
fn menu_width(e: &PaletteEntry) -> i32 {
    if e.popup_w > 0 {
        return e.popup_w;
    }
    e.children
        .iter()
        .filter(|c| c.kind != EntryKind::Separator)
        .map(|c| c.label.unwrap_or_default().chars().count() as i32 * 7 + 52)
        .max()
        .unwrap_or(120)
        .clamp(120, 560)
}

fn child_row(c: &PaletteEntry) -> PaletteChildRow {
    PaletteChildRow {
        kind: if c.kind == EntryKind::Separator {
            KIND_SEPARATOR
        } else {
            KIND_BUTTON
        },
        label: c.label.unwrap_or_default().to_string(),
        tip: c.tip.unwrap_or_default().to_string(),
        action: c.action_id.unwrap_or_default().to_string(),
    }
}

fn entry_row(e: &PaletteEntry) -> PaletteEntryRow {
    PaletteEntryRow {
        kind: entry_kind(e),
        label: e.label.unwrap_or_default().to_string(),
        // `icon: None` is the documented `icon00` default for
        // buttons/submenus; only separators carry no icon (an empty
        // name would render a blank rail button in `row_to_slint`).
        icon_name: match e.icon {
            Some(icon) => icon.to_string(),
            None if e.kind == EntryKind::Separator => String::new(),
            None => "icon00".to_string(),
        },
        tip: e.tip.unwrap_or_default().to_string(),
        action: e.action_id.unwrap_or_default().to_string(),
        menu_height: menu_height(e.children),
        menu_width: menu_width(e),
        top_offset: 0,
        spec_index: 0,
        rail_text: e.rail_text.unwrap_or_default().to_string(),
        children: e.children.iter().map(child_row).collect(),
    }
}

fn row_height(kind: i32) -> i32 {
    if kind == KIND_SEPARATOR {
        RAIL_SEPARATOR_HEIGHT
    } else {
        RAIL_ROW_HEIGHT
    }
}

/// Rows for the palette rail — `GetViewInsertSpec` (the rail shows the full
/// spec, including Image commands / Run C# code / Pause-Break).
pub fn palette_rows() -> Vec<PaletteEntryRow> {
    let mut rows: Vec<PaletteEntryRow> = view_insert_spec().iter().map(entry_row).collect();
    // Cumulative top offsets for the rail's overflow fit test — mirrors the
    // y each row would occupy in the unclipped Flow/VerticalStack column.
    let mut y = 0;
    for (i, r) in rows.iter_mut().enumerate() {
        r.top_offset = y;
        r.spec_index = i as i32;
        y += row_height(r.kind);
    }
    rows
}

/// Rows for the Edit > Insert clone / context menu (`GetCloneInsertSpec`).
/// Test-only: production consumers use `clone_insert_spec` directly.
#[cfg(test)]
pub fn clone_rows() -> Vec<PaletteEntryRow> {
    crate::insert_spec::clone_insert_spec()
        .iter()
        .map(entry_row)
        .collect()
}

/// Total pixel height of the rail column — feed `PaletteRail.entries-height`
/// (the clipped column can't measure `for` delegates, slint#407).
pub fn rail_content_height(rows: &[PaletteEntryRow]) -> i32 {
    rows.iter()
        .map(|r| {
            if r.kind == KIND_SEPARATOR {
                RAIL_SEPARATOR_HEIGHT
            } else {
                RAIL_ROW_HEIGHT
            }
        })
        .sum()
}

fn row_to_slint(r: &PaletteEntryRow) -> crate::PaletteEntry {
    crate::PaletteEntry {
        kind: r.kind,
        label: r.label.as_str().into(),
        icon: if r.icon_name.is_empty() {
            slint::Image::default()
        } else {
            crate::icons::rail_icon_image(&r.icon_name)
        },
        tip: r.tip.as_str().into(),
        action: r.action.as_str().into(),
        menu_height: r.menu_height,
        menu_width: r.menu_width,
        top_offset: r.top_offset,
        spec_index: r.spec_index,
        children: slint::ModelRc::new(slint::VecModel::from(
            r.children
                .iter()
                .map(|c| crate::PaletteChild {
                    kind: c.kind,
                    label: c.label.as_str().into(),
                    tip: c.tip.as_str().into(),
                    action: c.action.as_str().into(),
                })
                .collect::<Vec<_>>(),
        )),
    }
}

/// `MainWindow.palette-entries` model — the generated Slint `PaletteEntry`
/// structs with `main_*` icons decoded from the embedded assets. The
/// 24x24 `ImageScalingSize` equivalent happens in `palette_rail.slint`.
/// Icons are loaded once per call; callers should build this model once
/// and reuse the `ModelRc` rather than rebuilding per refresh.
pub fn palette_slint_entries() -> Vec<crate::PaletteEntry> {
    palette_rows().iter().map(row_to_slint).collect()
}

/// Rail row bottom edge in px — must match `palette_rail.slint`'s
/// `entry.top-offset * 1px + height <= item-avail` visibility test.
fn row_bottom_px(r: &PaletteEntryRow) -> i32 {
    r.top_offset + row_height(r.kind)
}

/// `VerticalStackWithOverflow`: entries whose bottom edge exceeds the
/// (overflow-button-reserved) column height move into the "»" dropdown.
/// `cutoff_px` is the rail's `item-avail` in px — the same value the Slint
/// rail uses for per-row visibility, so the two stay consistent.
pub fn palette_overflow_rows(cutoff_px: i32) -> Vec<PaletteEntryRow> {
    palette_rows()
        .into_iter()
        .filter(|r| row_bottom_px(r) > cutoff_px)
        .collect()
}

/// `MainWindow.palette-overflow-entries` — the hidden rail entries as Slint
/// models (same shape as [`palette_slint_entries`], pre-filtered).
pub fn palette_overflow_slint_entries(cutoff_px: i32) -> Vec<crate::PaletteEntry> {
    palette_overflow_rows(cutoff_px)
        .iter()
        .map(|r| {
            let mut e = row_to_slint(r);
            // The overflow dropdown lists the rail `ToolStripItem`s
            // themselves — the desktop UI renders their `Text` (rail string),
            // not the cloned menu label: "Insert mouse command", not
            // "Mouse command...". `tip` IS the rail Text except where an
            // explicit ToolTipText overrode it (Pause/Break ->
            // `rail_text`).
            if r.kind != KIND_SEPARATOR {
                e.label = rail_display_label(r).into();
            }
            e
        })
        .collect()
}

/// Content height of the overflow dropdown in px (the desktop UI auto-sizes the
/// `ToolStripDropDownMenu`): hidden entries render at menu-item metrics
/// (30px items / 6px separators, same as [`PalettePopup`] children) + 2px
/// border, matching `menu_height`'s border-box convention. The hidden SET is
/// still decided by rail-space `top_offset`/`row_height` — only the popup's
/// own row metrics differ.
pub fn palette_overflow_height(cutoff_px: i32) -> i32 {
    palette_overflow_rows(cutoff_px)
        .iter()
        .map(|r| {
            if r.kind == KIND_SEPARATOR {
                MENU_SEPARATOR_HEIGHT
            } else {
                MENU_ITEM_HEIGHT
            }
        })
        .sum::<i32>()
        + 2
}

/// The rail `ToolStripItem.Text` shown in the overflow dropdown —
/// `rail_text` override (Pause/Break), else `tip` (which IS the rail
/// Text except where ToolTipText overrode it), else the menu label.
fn rail_display_label(r: &PaletteEntryRow) -> String {
    if !r.rail_text.is_empty() {
        r.rail_text.clone()
    } else if !r.tip.is_empty() {
        r.tip.clone()
    } else {
        r.label.clone()
    }
}

/// Width of the overflow dropdown in px — same char-count estimate as
/// [`menu_width`] but over the hidden entries' own RAIL labels (what
/// `PaletteOverflowPopup` actually renders, not the menu labels).
pub fn palette_overflow_width(cutoff_px: i32) -> i32 {
    palette_overflow_rows(cutoff_px)
        .iter()
        .filter(|r| r.kind != KIND_SEPARATOR)
        .map(|r| rail_display_label(r).chars().count() as i32 * 7 + 52)
        .max()
        .unwrap_or(120)
        .clamp(120, 560)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rail_rows_match_spec_shape() {
        let rows = palette_rows();
        assert_eq!(rows.len(), 27);
        assert_eq!(rows.iter().filter(|r| r.kind != KIND_SEPARATOR).count(), 22);
        // Every dropdown carries a positive popup height.
        assert!(rows
            .iter()
            .filter(|r| r.kind == KIND_SUBMENU)
            .all(|r| r.menu_height > 0));
        // rail_content_height: 22*31 + 5*6 = 712px (separators are 6px —
        // ToolStripSeparator.Size = (57, 6) in toolStrip2).
        assert_eq!(rail_content_height(&rows), 712);
        // Clone drops Image group + following sep, Run C# code, Pause/Break.
        assert_eq!(clone_rows().len(), 23);
    }

    #[test]
    fn palette_missing_icon_falls_back_to_icon00_except_separators() {
        // Documented contract (insert_spec + PaletteEntryRow): a
        // button/submenu without an icon name uses the `icon00`
        // default; only separators carry no icon.
        let button = PaletteEntry {
            kind: EntryKind::Button,
            label: Some("Example..."),
            icon: None,
            tip: Some("Example"),
            action_id: Some("ExampleCommand"),
            children: &[],
            popup_w: 0,
            rail_text: None,
        };
        assert_eq!(entry_row(&button).icon_name, "icon00");
        assert!(crate::icons::embedded_icon_bytes("icon00").is_some());
        // The fallback must reach the rail as a real image, not the
        // blank image an empty name produces in `row_to_slint`
        // (`icon00` has no `_rail24` variant, so the 16px base is used).
        assert_eq!(row_to_slint(&entry_row(&button)).icon.size().width, 16);

        let separator = PaletteEntry {
            kind: EntryKind::Separator,
            label: None,
            icon: None,
            tip: None,
            action_id: None,
            children: &[],
            popup_w: 0,
            rail_text: None,
        };
        assert_eq!(entry_row(&separator).icon_name, "");
    }

    #[test]
    fn palette_rows_carry_dispatchable_entries_and_rail_icons() {
        let rows = palette_rows();
        let mut actions = std::collections::HashSet::new();
        let mut y = 0;
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(r.spec_index, i as i32);
            assert_eq!(r.top_offset, y);
            y += row_height(r.kind);
            if r.kind == KIND_SEPARATOR {
                assert!(r.label.is_empty() && r.action.is_empty());
                assert!(r.icon_name.is_empty() && r.children.is_empty());
                continue;
            }
            assert!(!r.label.is_empty() && !r.tip.is_empty(), "row {i}");
            assert!(
                crate::icons::embedded_icon_bytes(&format!("{}_rail24", r.icon_name)).is_some(),
                "row {i} icon {} has no rail asset",
                r.icon_name
            );
            if r.kind == KIND_BUTTON {
                assert!(!r.action.is_empty(), "row {i} button has no action");
                assert!(actions.insert(r.action.clone()), "duplicate {}", r.action);
                assert!(r.children.is_empty());
            } else {
                assert_eq!(r.kind, KIND_SUBMENU);
                assert!(r.action.is_empty() && !r.children.is_empty());
                // Popup size is the recorded designer width plus the
                // child-row metrics with the 2px border.
                assert!((120..=560).contains(&r.menu_width), "row {i} width");
                let expect_h: i32 = r
                    .children
                    .iter()
                    .map(|c| {
                        if c.kind == KIND_SEPARATOR {
                            MENU_SEPARATOR_HEIGHT
                        } else {
                            assert_eq!(c.kind, KIND_BUTTON);
                            assert!(!c.label.is_empty() && !c.action.is_empty());
                            MENU_ITEM_HEIGHT
                        }
                    })
                    .sum::<i32>()
                    + 2;
                assert_eq!(r.menu_height, expect_h, "row {i} height");
            }
        }
        assert_eq!(y, rail_content_height(&rows));

        // Slint model: separators get the empty image, every other
        // row a decoded 24px rail icon.
        for (r, e) in rows.iter().zip(palette_slint_entries()) {
            if r.kind == KIND_SEPARATOR {
                assert_eq!(e.icon.size().width, 0);
            } else {
                assert_eq!(e.icon.size().width, 24, "row {}", r.spec_index);
                assert_eq!(e.icon.size().height, 24, "row {}", r.spec_index);
            }
        }
    }

    #[test]
    fn palette_overflow_partitions_rail_at_every_cutoff() {
        let rows = palette_rows();
        for cutoff in -10..=720 {
            let overflow = palette_overflow_rows(cutoff);
            let visible = rows.iter().filter(|r| row_bottom_px(r) <= cutoff).count();
            // Overflow is exactly the hidden suffix: no row is both
            // shown and listed, and none vanishes.
            assert_eq!(visible + overflow.len(), rows.len(), "cutoff {cutoff}");
            for (j, r) in overflow.iter().enumerate() {
                assert_eq!(r.spec_index, (visible + j) as i32, "cutoff {cutoff}");
                assert!(row_bottom_px(r) > cutoff, "cutoff {cutoff}");
            }
            let expect_h: i32 = overflow
                .iter()
                .map(|r| {
                    if r.kind == KIND_SEPARATOR {
                        MENU_SEPARATOR_HEIGHT
                    } else {
                        MENU_ITEM_HEIGHT
                    }
                })
                .sum::<i32>()
                + 2;
            assert_eq!(palette_overflow_height(cutoff), expect_h, "cutoff {cutoff}");
            assert!(
                (120..=560).contains(&palette_overflow_width(cutoff)),
                "cutoff {cutoff} width"
            );
        }
        // Overflow Slint rows keep spec_index (submenu re-open) and
        // render the rail label, not the menu label.
        let entries = palette_overflow_slint_entries(0);
        assert_eq!(entries.len(), rows.len());
        for (r, e) in rows.iter().zip(&entries) {
            assert_eq!(e.spec_index, r.spec_index);
            if r.kind != KIND_SEPARATOR {
                assert_eq!(e.label.as_str(), rail_display_label(r));
            }
        }
    }

    #[test]
    fn icon_assets_exist() {
        // Every icon name used by the spec must resolve to a real asset.
        for e in view_insert_spec()
            .iter()
            .flat_map(|e| std::iter::once(e).chain(e.children.iter()))
        {
            if let Some(icon) = e.icon {
                assert!(
                    crate::icons::embedded_icon_bytes(icon).is_some(),
                    "missing embedded icon asset for {icon}"
                );
            }
        }
    }
}
