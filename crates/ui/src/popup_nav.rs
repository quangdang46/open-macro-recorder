//! the desktop UI `ToolStripDropDown` keyboard navigation for the three popup
//! surfaces that are neither the menu strip (`menu_nav`) nor the
//! right-click context menu (`context_nav`):
//!
//! - `Surface::Caret` — the RECORD/PLAY-special toolbar caret dropdowns
//!   (`DropDownMenu`, flat `MenuRow` list, `enabled` flag, no separators).
//! - `Surface::Palette` — the insert-rail submenu popup (`PalettePopup`,
//!   `PaletteChild` rows: kind 0 = item, 1 = separator).
//! - `Surface::Overflow` — the rail "»" overflow popup
//!   (`PaletteOverflowPopup`, `PaletteEntry` rows: kind 0 = item,
//!   1 = separator, 2 = submenu).
//!
//! .slint cannot iterate a model, so — like `menu_nav`/`context_nav` —
//! the "next selectable row" scan lives here in Rust where the resolved
//! row models are readable. The `.slint` side (`main_window.slint`
//! `kb.key-pressed`) only routes keys and renders the `*-hl` highlight
//! indices this module computes.
//!
//! the desktop UI semantics implemented:
//! - Up/Down move the highlight skipping disabled rows and separators;
//!   from "no highlight" Down selects the first selectable row and Up
//!   the last; no wrap at the ends (clamp).
//! - Enter activates the highlighted row exactly like its click
//!   (caret -> `toolbar-menu-action` + close; palette child ->
//!   `insert-command` + close; overflow item -> `insert-command` +
//!   close, overflow submenu -> open `PalettePopup`). No highlight ->
//!   nothing (the dropdown stays open).
//! - Right opens an overflow submenu row's popup (same as click/Enter).
//!   Left returns from an overflow-opened `PalettePopup` to the overflow
//!   popup (`from_overflow`); on every other surface Left does nothing —
//!   these are top-level `ToolStripDropDown`s with no parent menu.
//! - Esc closes the active popup.
//! - Type-ahead (`type_ahead`) moves the highlight to the next
//!   selectable row whose label starts with the needle, wrapping —
//!   same incremental-search rule as `menu_nav`/`context_nav`.

use crate::menu_nav::{fold_type_ahead_text, type_ahead_is_extended, NavKey};
use crate::{MenuRow, PaletteChild, PaletteEntry};
use slint::{Model, ModelRc};

/// Which of the three popups currently owns the keyboard. The `.slint`
/// states are mutually exclusive in practice; `gather` order is
/// caret > palette > overflow (documented in main_window.slint).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Surface {
    Caret,
    Palette,
    Overflow,
}

/// One row's keyboard-nav descriptor for the popup surfaces. Built from
/// the generated Slint structs by the `*_rows` helpers below.
#[derive(Clone, Debug, PartialEq)]
pub struct PopupRow {
    /// May be highlighted/activated (enabled && not a separator).
    pub selectable: bool,
    /// Row opens a submenu popup instead of firing an action
    /// (overflow kind == 2 only).
    pub submenu: bool,
    /// `PaletteEntry.spec_index` of the submenu target (-1 otherwise) —
    /// fed back to `palette-open-index` like the slint `open-submenu`.
    pub spec_index: i32,
    /// Dispatch id fired on Enter (`""` = none); `Caret` rows route to
    /// `toolbar-menu-action`, palette/overflow rows to `insert-command`.
    pub action: String,
    /// Row label for incremental search (type-ahead); `""` on
    /// separators. Matched case-insensitively as a prefix.
    pub text: String,
}

/// Inputs for one key press: which surface is active, its rows and the
/// current highlight. `from_overflow` is only meaningful for
/// `Surface::Palette`.
pub struct PopupNav<'a> {
    pub surface: Surface,
    pub rows: &'a [PopupRow],
    pub highlight: i32,
    /// The open `PalettePopup` was reached via the "»" overflow popup —
    /// Left restores the overflow popup (the desktop UI parent-dropdown rule).
    pub from_overflow: bool,
}

/// What Enter/Right should dispatch, mirroring the row's click path.
#[derive(Clone, Debug, PartialEq)]
pub enum Activate {
    /// Caret dropdown item -> `toolbar-menu-action` callback.
    Caret(String),
    /// Palette/overflow item -> `insert-command` callback.
    Insert(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PopupResult {
    /// New highlight for the active surface (-1 = none).
    pub highlight: i32,
    /// Close the active popup entirely (Esc, or item activation —
    /// activation also carries `activate`).
    pub close: bool,
    /// Fire this action, then close the popup.
    pub activate: Option<Activate>,
    /// Open `PalettePopup` for this `palette-entries` index — the same
    /// state transition as the slint `open-submenu` callback
    /// (overflow-open cleared, `from_overflow` set by the caller).
    pub open_submenu: Option<i32>,
    /// Left on an overflow-opened `PalettePopup`: reopen the overflow
    /// popup and highlight the row that owns the submenu.
    pub restore_overflow: bool,
}

/// First selectable row index, -1 when the surface has none.
fn first_sel(rows: &[PopupRow]) -> i32 {
    rows.iter()
        .position(|r| r.selectable)
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// Last selectable row index, -1 when the surface has none.
fn last_sel(rows: &[PopupRow]) -> i32 {
    rows.iter()
        .rposition(|r| r.selectable)
        .map(|i| i as i32)
        .unwrap_or(-1)
}

fn get(rows: &[PopupRow], i: i32) -> Option<&PopupRow> {
    if i >= 0 {
        rows.get(i as usize)
    } else {
        None
    }
}

/// Whether `i` currently highlights a selectable row of `rows`. A
/// highlight can go stale when the row set rebuilds under an open
/// popup (the highlighted row is removed, disabled or turned into a
/// separator); such a highlight names nothing Enter could activate.
fn sel_valid(rows: &[PopupRow], i: i32) -> bool {
    get(rows, i).map(|r| r.selectable).unwrap_or(false)
}

/// Up/Down: move the highlight skipping non-selectable rows. From -1,
/// Down lands on the first selectable row and Up on the last (the desktop UI
/// dropdown behaviour); at the ends the highlight clamps — no wrap. A
/// stale highlight on a now-non-selectable row with nowhere to step to
/// clears to -1 instead of pinning on a row Enter can never activate
/// (same rule as `menu_nav::vertical_step`).
fn vertical(rows: &[PopupRow], from: i32, dir: i32) -> i32 {
    // `from` can go stale when the row set shrinks under an open popup
    // (palette overflow rebuilds on resize) — an out-of-range index would
    // otherwise pin the highlight forever since both scans return `from`.
    let from = if from >= rows.len() as i32 { -1 } else { from };
    if from < 0 {
        return if dir > 0 {
            first_sel(rows)
        } else {
            last_sel(rows)
        };
    }
    let mut i = from + dir;
    while i >= 0 && (i as usize) < rows.len() {
        if rows[i as usize].selectable {
            return i;
        }
        i += dir;
    }
    if sel_valid(rows, from) {
        from
    } else {
        -1
    }
}

/// Home/End target: first/last selectable row.
fn edge(rows: &[PopupRow], first: bool) -> i32 {
    if first {
        first_sel(rows)
    } else {
        last_sel(rows)
    }
}

/// PageUp/PageDown: advance the highlight up to `PAGE_ROWS` selectable
/// rows in `dir`, stopping at the end. From -1 PageDown lands on the
/// first selectable row and PageUp on the last.
fn page(rows: &[PopupRow], from: i32, dir: i32) -> i32 {
    // Same stale-index guard as `vertical`.
    let from = if from >= rows.len() as i32 { -1 } else { from };
    if from < 0 {
        return if dir > 0 {
            first_sel(rows)
        } else {
            last_sel(rows)
        };
    }
    let mut cur = from;
    for _ in 0..crate::menu_nav::PAGE_ROWS {
        // `vertical` clamps at the ends by returning `from`, and clears
        // a stale non-selectable highlight to -1 — stop on either, or
        // the next iteration would restart from the edge row and turn
        // the clear into a page move.
        let next = vertical(rows, cur, dir);
        if next < 0 || next == cur {
            cur = next;
            break;
        }
        cur = next;
    }
    cur
}

/// Index of the next selectable row whose `text` starts with `needle`
/// (already in `fold_type_ahead_text` form), searching AFTER `from`
/// and wrapping (an extended needle stays on `from` while it still
/// matches) — the desktop UI dropdown incremental search cycles.
/// `from` may be -1 (searches from the top). -1 when none. `extend`
/// is whether the needle as typed had more than one unit (see
/// `type_ahead_is_extended`).
fn type_match(rows: &[PopupRow], needle: &str, from: i32, extend: bool) -> i32 {
    let n = rows.len() as i32;
    if n == 0 {
        return -1;
    }
    // `from` can be stale when the row set shrank under an open popup —
    // an out-of-range index would make `rem_euclid` start the search at
    // an arbitrary row. Same guard as `vertical`: search from the top.
    let from = if from < -1 || from >= n { -1 } else { from };
    // Extending the buffer ("s" -> "sa") must stay on the row the
    // shorter prefix already landed on while it still matches —
    // searching after it on every keystroke ping-pongs between
    // same-prefix rows (Save / Save as...) and never settles. A
    // fresh or same-char-restarted buffer (one char) still cycles
    // to the next match. Same rule as the command list type-ahead.
    if extend && from >= 0 {
        let r = &rows[from as usize];
        if r.selectable && fold_type_ahead_text(&r.text).starts_with(needle) {
            return from;
        }
    }
    for off in 1..=n {
        let i = (from + off).rem_euclid(n);
        let r = &rows[i as usize];
        if r.selectable && fold_type_ahead_text(&r.text).starts_with(needle) {
            return i;
        }
    }
    -1
}

/// Advance the popup navigation state by one key press. `key` is a
/// `menu_nav::NavKey`; Alt/F10 are ignored (menu-strip only — the .slint
/// router never forwards them here).
pub fn nav_key(nav: &PopupNav, key: NavKey) -> PopupResult {
    let mut res = PopupResult {
        highlight: nav.highlight,
        ..Default::default()
    };
    let rows = nav.rows;

    match key {
        NavKey::Up => res.highlight = vertical(rows, nav.highlight, -1),
        NavKey::Down => res.highlight = vertical(rows, nav.highlight, 1),
        NavKey::Home | NavKey::End => res.highlight = edge(rows, key == NavKey::Home),
        NavKey::PageUp | NavKey::PageDown => {
            res.highlight = page(
                rows,
                nav.highlight,
                if key == NavKey::PageDown { 1 } else { -1 },
            )
        }
        NavKey::Enter | NavKey::Space => {
            // Enter on a highlighted row does exactly what its click
            // does; no highlight -> nothing (dropdown stays open).
            // A Space during a live type-ahead search never reaches
            // here — the shell routes it into the buffer
            // (`extend_with_space`) so it crosses a label blank.
            if let Some(row) = get(rows, nav.highlight) {
                // the desktop UI: a disabled ToolStripMenuItem never expands
                // its dropdown — `submenu` rows still require selectable.
                if row.selectable && row.submenu {
                    // Overflow kind-2 row: open its PalettePopup (same
                    // as Right/click). Palette children never carry
                    // `submenu` (child_row emits only 0/1).
                    res.open_submenu = Some(row.spec_index);
                } else if row.selectable && !row.action.is_empty() {
                    res.activate = Some(match nav.surface {
                        Surface::Caret => Activate::Caret(row.action.clone()),
                        Surface::Palette | Surface::Overflow => {
                            Activate::Insert(row.action.clone())
                        }
                    });
                    res.close = true;
                }
            }
        }
        NavKey::Right => {
            // Only the overflow popup has submenu rows; caret/palette
            // popups are single-level ToolStripDropDowns — Right is a
            // no-op there (the desktop UI: no parent/child to move to).
            if nav.surface == Surface::Overflow {
                if let Some(row) = get(rows, nav.highlight) {
                    if row.selectable && row.submenu {
                        res.open_submenu = Some(row.spec_index);
                    }
                }
            }
        }
        NavKey::Left => {
            // the desktop UI: Left closes a dropdown back to its PARENT
            // dropdown. Only a PalettePopup opened from the "»" overflow
            // popup has one; every other surface is top-level -> no-op.
            if nav.surface == Surface::Palette && nav.from_overflow {
                res.restore_overflow = true;
            }
        }
        NavKey::Esc => {
            // the desktop UI Esc closes the INNERMOST dropdown: a PalettePopup
            // reached via the "»" overflow popup peels back to the
            // overflow popup (same as Left), it does not drop both.
            if nav.surface == Surface::Palette && nav.from_overflow {
                res.restore_overflow = true;
            } else {
                res.close = true;
            }
        }
        NavKey::Alt | NavKey::F10 => {}
    }

    res
}

/// Popup/dropdown incremental search (the desktop UI `ToolStripDropDown`
/// type-ahead). `needle` is the caller's accumulated buffer; matching
/// is case-insensitive (lowered here, so callers need not pre-lower —
/// the shared buffer keeps the typed case).
/// Returns the new highlight — unchanged when nothing matches, except
/// that a stale highlight (row removed/disabled under the open popup)
/// clears to -1 instead of being written back. A match only moves the
/// highlight; a submenu row does NOT auto-open (same as arrow-key
/// navigation — Right/Enter descends).
pub fn type_ahead(nav: &PopupNav, needle: &str) -> i32 {
    if needle.is_empty() {
        return nav.highlight;
    }
    let extend = type_ahead_is_extended(needle);
    let hit = type_match(
        nav.rows,
        &fold_type_ahead_text(needle),
        nav.highlight,
        extend,
    );
    if hit >= 0 {
        hit
    } else if sel_valid(nav.rows, nav.highlight) {
        nav.highlight
    } else {
        -1
    }
}

// ---- PopupRow builders (generated Slint structs -> pure data) ---------

/// Caret dropdown rows (`DropDownMenu` `MenuRow`s). `enabled == false`
/// rows are skipped like the desktop UI disabled `ToolStripMenuItem`s.
pub fn caret_rows(items: &ModelRc<MenuRow>) -> Vec<PopupRow> {
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|r| PopupRow {
            selectable: r.enabled,
            submenu: false,
            spec_index: -1,
            action: r.action.to_string(),
            text: r.label.to_string(),
        })
        .collect()
}

/// `PalettePopup` child rows. `PaletteChild.kind`: 0 = item, 1 =
/// separator (palette.rs `child_row` never emits kind 2 — rail submenu
/// children are flat).
pub fn palette_rows(children: &ModelRc<PaletteChild>) -> Vec<PopupRow> {
    (0..children.row_count())
        .filter_map(|i| children.row_data(i))
        .map(|c| PopupRow {
            selectable: c.kind != 1,
            submenu: false,
            spec_index: -1,
            action: c.action.to_string(),
            text: c.label.to_string(),
        })
        .collect()
}

/// `PaletteOverflowPopup` rows (`PaletteEntry`s). kind 0 = item,
/// 1 = separator, 2 = submenu (opens `PalettePopup` via `spec_index`,
/// same as the slint `open-submenu` callback).
pub fn overflow_rows(entries: &ModelRc<PaletteEntry>) -> Vec<PopupRow> {
    (0..entries.row_count())
        .filter_map(|i| entries.row_data(i))
        .map(|e| PopupRow {
            selectable: e.kind != 1,
            submenu: e.kind == 2,
            spec_index: e.spec_index,
            action: e.action.to_string(),
            text: e.label.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(selectable: bool, submenu: bool, spec: i32, action: &str, text: &str) -> PopupRow {
        PopupRow {
            selectable,
            submenu,
            spec_index: spec,
            action: action.to_string(),
            text: text.to_string(),
        }
    }

    /// caret-like flat list: item, disabled, item.
    fn caret() -> Vec<PopupRow> {
        vec![
            row(true, false, -1, "a", "Alpha"),
            row(false, false, -1, "", "Beta"),
            row(true, false, -1, "c", "Gamma"),
        ]
    }

    /// palette-like children: item, separator, item.
    fn palette() -> Vec<PopupRow> {
        vec![
            row(true, false, -1, "p0", "One"),
            row(false, false, -1, "", ""),
            row(true, false, -1, "p2", "Two"),
        ]
    }

    /// overflow-like entries: item, separator, submenu, item.
    fn overflow() -> Vec<PopupRow> {
        vec![
            row(true, false, -1, "o0", "First"),
            row(false, false, -1, "", ""),
            row(true, true, 7, "", "Group"),
            row(true, false, -1, "o3", "Last"),
        ]
    }

    fn nav<'a>(surface: Surface, rows: &'a [PopupRow], hl: i32, from_ov: bool) -> PopupNav<'a> {
        PopupNav {
            surface,
            rows,
            highlight: hl,
            from_overflow: from_ov,
        }
    }

    #[test]
    fn down_from_nothing_selects_first_and_up_selects_last() {
        let rows = caret();
        let res = nav_key(&nav(Surface::Caret, &rows, -1, false), NavKey::Down);
        assert_eq!(res.highlight, 0);
        // Up from -1 selects the LAST selectable row (the desktop UI).
        let res = nav_key(&nav(Surface::Caret, &rows, -1, false), NavKey::Up);
        assert_eq!(res.highlight, 2);
    }

    #[test]
    fn vertical_skips_disabled_and_clamps_without_wrap() {
        let rows = caret();
        // Down from 0 skips the disabled row at 1 -> 2; Down again clamps.
        let res = nav_key(&nav(Surface::Caret, &rows, 0, false), NavKey::Down);
        assert_eq!(res.highlight, 2);
        let res = nav_key(
            &nav(Surface::Caret, &rows, res.highlight, false),
            NavKey::Down,
        );
        assert_eq!(res.highlight, 2);
        // Up from 2 skips disabled -> 0; Up again clamps.
        let res = nav_key(&nav(Surface::Caret, &rows, 2, false), NavKey::Up);
        assert_eq!(res.highlight, 0);
        let res = nav_key(
            &nav(Surface::Caret, &rows, res.highlight, false),
            NavKey::Up,
        );
        assert_eq!(res.highlight, 0);
    }

    #[test]
    fn enter_activates_caret_and_closes() {
        let rows = caret();
        let res = nav_key(&nav(Surface::Caret, &rows, 0, false), NavKey::Enter);
        assert_eq!(res.activate, Some(Activate::Caret("a".into())));
        assert!(res.close);
        // No highlight -> nothing, popup stays open.
        let res = nav_key(&nav(Surface::Caret, &rows, -1, false), NavKey::Enter);
        assert!(res.activate.is_none());
        assert!(!res.close);
    }

    #[test]
    fn palette_enter_inserts_and_esc_closes() {
        let rows = palette();
        let res = nav_key(&nav(Surface::Palette, &rows, 2, false), NavKey::Enter);
        assert_eq!(res.activate, Some(Activate::Insert("p2".into())));
        assert!(res.close);
        let res = nav_key(&nav(Surface::Palette, &rows, 0, false), NavKey::Esc);
        assert!(res.close);
        assert!(res.activate.is_none());
    }

    #[test]
    fn overflow_right_and_enter_open_submenu() {
        let rows = overflow();
        let res = nav_key(&nav(Surface::Overflow, &rows, 2, false), NavKey::Right);
        assert_eq!(res.open_submenu, Some(7));
        assert!(!res.close);
        let res = nav_key(&nav(Surface::Overflow, &rows, 2, false), NavKey::Enter);
        assert_eq!(res.open_submenu, Some(7));
        assert!(!res.close);
        // Item row Enter -> insert-command + close.
        let res = nav_key(&nav(Surface::Overflow, &rows, 3, false), NavKey::Enter);
        assert_eq!(res.activate, Some(Activate::Insert("o3".into())));
        assert!(res.close);
    }

    #[test]
    fn left_only_restores_overflow_parent() {
        let rows = palette();
        // PalettePopup opened from overflow -> Left restores it.
        let res = nav_key(&nav(Surface::Palette, &rows, 0, true), NavKey::Left);
        assert!(res.restore_overflow);
        assert!(!res.close);
        // Rail-opened PalettePopup has no parent -> Left is a no-op.
        let res = nav_key(&nav(Surface::Palette, &rows, 0, false), NavKey::Left);
        assert!(!res.restore_overflow);
        assert!(!res.close);
        // Caret/overflow are top-level -> Left never acts.
        let c = caret();
        assert!(!nav_key(&nav(Surface::Caret, &c, 0, false), NavKey::Left).close);
        let o = overflow();
        assert!(!nav_key(&nav(Surface::Overflow, &o, 0, false), NavKey::Left).close);
    }

    #[test]
    fn type_ahead_moves_highlight_wrapping() {
        let rows = palette();
        let n = nav(Surface::Palette, &rows, 0, false);
        // "t" matches "Two" at index 2.
        assert_eq!(type_ahead(&n, "t"), 2);
        // Searching after 2 wraps to "One" at 0.
        assert_eq!(type_ahead(&nav(Surface::Palette, &rows, 2, false), "o"), 0);
        // No match keeps the highlight.
        assert_eq!(type_ahead(&n, "zzz"), 0);
        // From -1 the search starts at the top.
        assert_eq!(type_ahead(&nav(Surface::Palette, &rows, -1, false), "t"), 2);
    }

    #[test]
    fn type_ahead_extending_prefix_stays_on_match() {
        // Same extend-prefix rule as the command list / menu strip:
        // "s" -> "sa" stays on Save instead of ping-ponging to
        // "Save as..."; a fresh single char still cycles.
        let rows = vec![
            row(true, false, -1, "a", "Save"),
            row(true, false, -1, "b", "Save as..."),
            row(true, false, -1, "c", "Select all"),
        ];
        let hl = type_ahead(&nav(Surface::Caret, &rows, -1, false), "s");
        assert_eq!(hl, 0);
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, hl, false), "sa"), 0);
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, hl, false), "s"), 1);
    }

    #[test]
    fn type_ahead_space_separators_fold_on_both_sides() {
        // Same shared fold as `menu_nav`/`context_nav`: a typed
        // separator crosses the plain-Space blank in a static
        // label, and a label carrying a separator matches a
        // plain-Space needle.
        let rows = vec![
            row(true, false, -1, "a", "Save"),
            row(true, false, -1, "b", "Save as..."),
            row(true, false, -1, "c", "Select\u{00a0}all"),
        ];
        let n = nav(Surface::Caret, &rows, -1, false);
        assert_eq!(type_ahead(&n, "save\u{202f}as"), 1);
        assert_eq!(type_ahead(&n, "select all"), 2);
    }

    #[test]
    fn type_ahead_unicode_uppercase_needle_matches_and_cycles() {
        // The shared buffer keeps the typed case (Shift+letter,
        // IME-committed syllables), so matching must fold case here
        // like `menu_nav` — an uppercase/accented needle is not a
        // dead search.
        let rows = vec![
            row(true, false, -1, "a", "Đóng"),
            row(true, false, -1, "b", "Đổi tên"),
            row(true, false, -1, "c", "İstanbul"),
            row(true, false, -1, "d", "İzmir"),
            row(true, false, -1, "e", "Istanbul"),
        ];
        let hl = type_ahead(&nav(Surface::Caret, &rows, -1, false), "Đ");
        assert_eq!(hl, 0);
        // Extended prefix stays on the match.
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, hl, false), "ĐỔ"), 1);
        // A single char whose lowercase expands (İ -> i + combining
        // dot) still counts as a fresh search, so repeating it
        // cycles instead of sticking on the first match.
        let hl = type_ahead(&nav(Surface::Caret, &rows, -1, false), "İ");
        assert_eq!(hl, 2);
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, hl, false), "İ"), 3);
        // Plain "I" folds to "i", which also prefixes the lowered
        // İ rows (i + combining dot) — same as `menu_nav` — so it
        // lands on the first of them and cycles through to Istanbul.
        let hl = type_ahead(&nav(Surface::Caret, &rows, -1, false), "I");
        assert_eq!(hl, 2);
        let hl = type_ahead(&nav(Surface::Caret, &rows, hl, false), "I");
        assert_eq!(hl, 3);
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, hl, false), "I"), 4);
    }

    #[test]
    fn type_ahead_matches_decomposed_and_precomposed_on_both_sides() {
        // Same shared fold as `menu_nav`/`context_nav`: a
        // decomposed needle reaches a precomposed label and the
        // reverse, including Vietnamese stacked marks.
        let rows = vec![
            row(true, false, -1, "a", "ti\u{1ebf}ng"),
            row(true, false, -1, "b", "tie\u{302}\u{301}ng2"),
            row(true, false, -1, "c", "Save"),
        ];
        let n = nav(Surface::Caret, &rows, -1, false);
        assert_eq!(type_ahead(&n, "tie\u{302}\u{301}"), 0);
        assert_eq!(type_ahead(&n, "ti\u{1ebf}ng2"), 1);
    }

    #[test]
    fn esc_on_overflow_opened_palette_restores_parent() {
        // the desktop UI Esc closes the INNERMOST dropdown — a PalettePopup
        // reached via "»" peels back to the overflow popup, same as Left.
        let rows = palette();
        let res = nav_key(&nav(Surface::Palette, &rows, 0, true), NavKey::Esc);
        assert!(res.restore_overflow);
        assert!(!res.close);
        // A rail-opened PalettePopup (no parent) still closes outright.
        let res = nav_key(&nav(Surface::Palette, &rows, 0, false), NavKey::Esc);
        assert!(res.close);
        assert!(!res.restore_overflow);
        // Caret/overflow popups are top-level — Esc closes them.
        let c = caret();
        assert!(nav_key(&nav(Surface::Caret, &c, 0, false), NavKey::Esc).close);
        let o = overflow();
        assert!(nav_key(&nav(Surface::Overflow, &o, 0, false), NavKey::Esc).close);
    }

    #[test]
    fn home_end_page_and_space_keys() {
        let rows = caret(); // selectable: 0, 2
                            // Home/End jump to the selectable edges.
        let res = nav_key(&nav(Surface::Caret, &rows, 2, false), NavKey::Home);
        assert_eq!(res.highlight, 0);
        let res = nav_key(&nav(Surface::Caret, &rows, 0, false), NavKey::End);
        assert_eq!(res.highlight, 2);
        // Page keys move a page (fewer than PAGE_ROWS rows -> the end).
        let res = nav_key(&nav(Surface::Caret, &rows, 0, false), NavKey::PageDown);
        assert_eq!(res.highlight, 2);
        let res = nav_key(&nav(Surface::Caret, &rows, 2, false), NavKey::PageUp);
        assert_eq!(res.highlight, 0);
        // Space activates the highlighted row like Enter.
        let res = nav_key(&nav(Surface::Caret, &rows, 0, false), NavKey::Space);
        assert_eq!(res.activate, Some(Activate::Caret("a".into())));
        assert!(res.close);
    }

    #[test]
    fn separators_and_disabled_are_never_landed_on() {
        // palette(): index 1 is a separator; caret(): index 1 disabled.
        let p = palette();
        let res = nav_key(&nav(Surface::Palette, &p, 0, false), NavKey::Down);
        assert_eq!(res.highlight, 2);
        let c = caret();
        let res = nav_key(&nav(Surface::Caret, &c, 0, false), NavKey::Down);
        assert_eq!(res.highlight, 2);
    }

    #[test]
    fn disabled_submenu_row_never_opens() {
        // the desktop UI: a disabled ToolStripMenuItem does not expand on
        // Enter/Right even when it carries children — `submenu` rows
        // still require `selectable`.
        let rows = vec![
            row(true, false, -1, "o0", "First"),
            row(false, true, 9, "", "DisabledGroup"), // kind-2, disabled
            row(true, true, 7, "", "Group"),
        ];
        // Enter on the disabled submenu row: nothing opens.
        let res = nav_key(&nav(Surface::Overflow, &rows, 1, false), NavKey::Enter);
        assert!(res.open_submenu.is_none());
        assert!(res.activate.is_none());
        assert!(!res.close);
        // Right on the disabled submenu row: nothing opens either.
        let res = nav_key(&nav(Surface::Overflow, &rows, 1, false), NavKey::Right);
        assert!(res.open_submenu.is_none());
        // The enabled submenu row right after still opens normally.
        let res = nav_key(&nav(Surface::Overflow, &rows, 2, false), NavKey::Enter);
        assert_eq!(res.open_submenu, Some(7));
        let res = nav_key(&nav(Surface::Overflow, &rows, 2, false), NavKey::Right);
        assert_eq!(res.open_submenu, Some(7));
        // Type-ahead also skips the disabled row: "g" matches "Group"
        // at index 2 (the disabled "DisabledGroup" is not selectable);
        // "d" only matches the disabled row, so the highlight stays.
        assert_eq!(type_ahead(&nav(Surface::Overflow, &rows, 0, false), "g"), 2);
        assert_eq!(type_ahead(&nav(Surface::Overflow, &rows, 0, false), "d"), 0);
    }

    #[test]
    fn stale_nonselectable_highlight_clears_instead_of_pinning() {
        // The highlighted row can stop being selectable under an open
        // popup (a caret item's `enabled` binding flips, a rebuilt row
        // set puts a separator/disabled row at the kept index). With no
        // selectable row in the pressed direction the highlight must
        // clear to "none" — pinning it on a row Enter can never
        // activate leaves every later Down/Up press equally stuck,
        // because the scan keeps starting from the dead row.
        let rows = vec![
            row(true, false, -1, "a", "Alpha"),
            row(false, false, -1, "", "Beta"), // highlighted, now disabled
            row(false, false, -1, "", ""),     // separator
        ];
        for key in [NavKey::Down, NavKey::PageDown] {
            let res = nav_key(&nav(Surface::Caret, &rows, 1, false), key);
            assert_eq!(res.highlight, -1, "{key:?} must clear stale highlight");
        }
        // The next press then recovers from an edge as usual.
        let res = nav_key(&nav(Surface::Caret, &rows, -1, false), NavKey::Down);
        assert_eq!(res.highlight, 0);
        // Symmetric upward: stale separator highlight, selectable only
        // below it.
        let rows = vec![
            row(false, false, -1, "", ""),
            row(false, false, -1, "", ""), // highlighted separator
            row(true, false, -1, "c", "Gamma"),
        ];
        for key in [NavKey::Up, NavKey::PageUp] {
            let res = nav_key(&nav(Surface::Palette, &rows, 1, false), key);
            assert_eq!(res.highlight, -1, "{key:?} must clear stale highlight");
        }
        // A selectable row in the pressed direction is still reached
        // from the stale row, and a valid highlight at the end still
        // clamps instead of clearing.
        let res = nav_key(&nav(Surface::Palette, &rows, 1, false), NavKey::Down);
        assert_eq!(res.highlight, 2);
        let res = nav_key(&nav(Surface::Palette, &rows, 2, false), NavKey::Down);
        assert_eq!(res.highlight, 2);
        // All-disabled surface: every move key clears a stale highlight.
        let rows = vec![
            row(false, false, -1, "", "Alpha"),
            row(false, false, -1, "", "Beta"),
        ];
        for key in [
            NavKey::Down,
            NavKey::Up,
            NavKey::Home,
            NavKey::End,
            NavKey::PageDown,
            NavKey::PageUp,
        ] {
            let res = nav_key(&nav(Surface::Caret, &rows, 1, false), key);
            assert_eq!(res.highlight, -1, "{key:?} must clear stale highlight");
        }
    }

    #[test]
    fn type_ahead_no_match_clears_stale_highlight() {
        // No match keeps a VALID highlight (pinned above), but a stale
        // one — past the shrunken row set or on a now-disabled row —
        // must clear instead of being written back unchanged, or it
        // outlives the rebuild indefinitely.
        let rows = caret(); // selectable: 0, 2; disabled: 1
        assert_eq!(
            type_ahead(&nav(Surface::Caret, &rows, 99, false), "zzz"),
            -1
        );
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, 1, false), "zzz"), -1);
        assert_eq!(type_ahead(&nav(Surface::Caret, &[], 3, false), "a"), -1);
        // A match from a stale highlight still lands normally.
        assert_eq!(type_ahead(&nav(Surface::Caret, &rows, 99, false), "g"), 2);
    }

    #[test]
    fn page_moves_exactly_page_rows_and_extreme_highlight_never_panics() {
        // 15 selectable rows with a separator after every fifth:
        // selectable indices 0..=4, 6..=10, 12..=16.
        let mut rows = Vec::new();
        for i in 0..15 {
            rows.push(row(true, false, -1, "x", &format!("Item{i}")));
            if i % 5 == 4 {
                rows.push(row(false, false, -1, "", ""));
            }
        }
        // PageDown advances PAGE_ROWS (10) selectable rows, skipping
        // separators without counting them: 0 -> 12 (the 11th selectable).
        let res = nav_key(&nav(Surface::Overflow, &rows, 0, false), NavKey::PageDown);
        assert_eq!(res.highlight, 12);
        let res = nav_key(
            &nav(Surface::Overflow, &rows, res.highlight, false),
            NavKey::PageUp,
        );
        assert_eq!(res.highlight, 0);
        // From no highlight a page key lands on the edge row only.
        let res = nav_key(&nav(Surface::Overflow, &rows, -1, false), NavKey::PageDown);
        assert_eq!(res.highlight, 0);
        let res = nav_key(&nav(Surface::Overflow, &rows, -1, false), NavKey::PageUp);
        assert_eq!(res.highlight, 16);
        // Extreme stale highlights recover to an edge / stay inert,
        // never panic or overflow.
        for hl in [i32::MIN, -2, i32::MAX] {
            let res = nav_key(&nav(Surface::Overflow, &rows, hl, false), NavKey::Down);
            assert_eq!(res.highlight, 0, "Down from {hl}");
            let res = nav_key(&nav(Surface::Overflow, &rows, hl, false), NavKey::Up);
            assert_eq!(res.highlight, 16, "Up from {hl}");
            let res = nav_key(&nav(Surface::Overflow, &rows, hl, false), NavKey::Enter);
            assert!(res.activate.is_none() && !res.close, "Enter from {hl}");
            assert_eq!(
                type_ahead(&nav(Surface::Overflow, &rows, hl, false), "item1"),
                1,
                "type-ahead from {hl}"
            );
        }
    }
}
