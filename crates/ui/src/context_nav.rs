//! the desktop UI `ContextMenuStrip` keyboard navigation — the state machine
//! behind `MainWindow.context-nav-key` (the `lstContextMenu` popup's
//! ToolStripMenuItem arrow/Enter/Esc/type-ahead behaviour).
//!
//! .slint cannot iterate a model (no loops in expressions, recursion is
//! rejected as a binding loop), so the "next selectable row" scan lives
//! here in Rust where the resolved `context-menu-items` tree is
//! readable. The `.slint` side only routes keys and renders the
//! `context-nav-*` state this module computes. Mirrors `menu_nav.rs`;
//! the differences are the level shape (no menu-bar title level, no
//! menu cycling) and that Left/Esc at the top level dismiss the whole
//! menu (a context menu has no parent to return to).
//!
//! Level model (mirrors the panel stack in `context_menu.slint`):
//!   Top   — `ContextMenuPanel` rows (`context-nav-sel-top`)
//!   Sub   — the open `ContextMenuSubPanel` rows (`context-nav-sel-sub`)
//!   Leaf  — the open `ContextMenuLeafPanel` rows (`context-nav-sel-leaf`)
//!
//! `sub1`/`sub2` are the open popup row indices (top->sub, sub->leaf).
//! Selection never lands on `separator` or `enabled:false` rows —
//! the desktop UI skips them entirely. There is no `visible` flag on the
//! context-menu structs (every row renders).

use crate::menu_nav::{fold_type_ahead_text, type_ahead_is_extended, NavKey, NavRow};
use crate::{
    ContextMenuItem as SlintItem, ContextMenuLeaf as SlintLeaf, ContextMenuSubItem as SlintSubItem,
};
use slint::{Model, ModelRc};

/// Mirror of the `MainWindow` `context-nav-*` properties. `-1` = "none"
/// for every index, matching the `.slint` property defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextNavState {
    /// Highlighted row per level.
    pub sel_top: i32,
    pub sel_sub: i32,
    pub sel_leaf: i32,
    /// Open popup row indices: top->sub1 (sub panel), sub->sub2 (leaf).
    pub sub1: i32,
    pub sub2: i32,
}

impl Default for ContextNavState {
    fn default() -> Self {
        Self {
            sel_top: -1,
            sel_sub: -1,
            sel_leaf: -1,
            sub1: -1,
            sub2: -1,
        }
    }
}

/// Row sets for the levels BELOW the current one. `sub` describes the
/// `ContextMenuSubPanel` open on top row `sub1` (empty when closed);
/// `leaf` describes the `ContextMenuLeafPanel` open on sub row `sub2`.
pub struct ContextNavCtx<'a> {
    pub top: &'a [NavRow],
    pub sub: &'a [NavRow],
    pub leaf: &'a [NavRow],
}

pub struct ContextNavResult {
    pub state: ContextNavState,
    /// Action id to dispatch through `context-menu-action`, then close
    /// the menu (same routing as a mouse click on the row).
    pub activate: Option<String>,
    /// `true` when the whole menu should close without activating —
    /// the desktop UI Esc/Left on the top level of a context menu.
    pub dismiss: bool,
}

/// First selectable row index, -1 when the level has none.
pub fn first_sel(rows: &[NavRow]) -> i32 {
    rows.iter()
        .position(|r| r.selectable)
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// Last selectable row index, -1 when the level has none.
fn last_sel(rows: &[NavRow]) -> i32 {
    rows.iter()
        .rposition(|r| r.selectable)
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// Next selectable row after `from` in direction `dir` (+1/-1);
/// -1 when the level ends (the desktop UI does not wrap vertically). From
/// "no highlight" (-1) Down lands on the first selectable row and Up
/// on the last — the the desktop UI `ToolStripDropDown` rule shared with
/// `menu_nav`/`popup_nav`.
fn step(rows: &[NavRow], from: i32, dir: i32) -> i32 {
    // `from` can go stale when the row set shrinks under an open menu —
    // an out-of-range index would otherwise pin the highlight forever
    // since the scan below returns -1.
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
    -1
}

/// Home/End target: first/last selectable row.
fn edge_sel(rows: &[NavRow], first: bool) -> i32 {
    if first {
        first_sel(rows)
    } else {
        last_sel(rows)
    }
}

/// PageUp/PageDown: advance the highlight up to `PAGE_ROWS` selectable
/// rows in `dir`, stopping at the level's end. From "no highlight"
/// (-1) PageDown lands on the first selectable row and PageUp on the
/// last (same rule as `step`). A stale `from` past the shrunken row
/// set recovers the same way — the recovery landing is the whole
/// move, not page step 1 of a further page. Returns `from` when
/// nothing moved, and -1 when the level has no selectable row at all
/// (so a stale highlight on a disabled row clears instead of
/// pinning). Mirrors `menu_nav::page_step`.
fn page_step(rows: &[NavRow], from: i32, dir: i32) -> i32 {
    if from < 0 || from >= rows.len() as i32 {
        return if dir > 0 {
            first_sel(rows)
        } else {
            last_sel(rows)
        };
    }
    if first_sel(rows) < 0 {
        return -1;
    }
    let mut cur = from;
    for _ in 0..crate::menu_nav::PAGE_ROWS {
        let next = step(rows, cur, dir);
        if next < 0 || next == cur {
            break;
        }
        cur = next;
    }
    // No move from a stale (non-selectable) highlight clears it, same
    // as `vertical_step`; a selectable row at the level's end stays.
    if cur == from && !sel_valid(rows, from) {
        -1
    } else {
        cur
    }
}

fn get(rows: &[NavRow], i: i32) -> Option<&NavRow> {
    if i >= 0 {
        rows.get(i as usize)
    } else {
        None
    }
}

/// Whether `i` currently highlights a selectable row of `rows`. A
/// selection can go stale when the row set rebuilds under an open
/// menu (the highlighted row is removed, disabled or turned into a
/// separator); such a highlight names nothing Enter could activate.
fn sel_valid(rows: &[NavRow], i: i32) -> bool {
    get(rows, i).map(|r| r.selectable).unwrap_or(false)
}

/// Up/Down target: the next selectable row, the current row when the
/// level simply ends there (no vertical wrap), or -1 when the
/// current highlight is stale and there is nowhere to step to — the
/// stale index clears so the next press starts from an edge instead
/// of pinning on a disabled/separator row forever.
fn vertical_step(rows: &[NavRow], from: i32, dir: i32) -> i32 {
    let next = step(rows, from, dir);
    if next >= 0 {
        next
    } else if sel_valid(rows, from) {
        from
    } else {
        -1
    }
}

/// Collapse stale popup indices to the parent level. `sub1`/`sub2`
/// can outlive the row they named (row set rebuilt under the open
/// menu, or the row stopped being a submenu parent); trusting them
/// would trap the keyboard in an empty level where arrows and
/// type-ahead do nothing and Esc is spent closing a popup that is
/// not there. Mirrors `menu_nav::sanitize`.
fn sanitize(s: &mut ContextNavState, ctx: &ContextNavCtx) {
    if s.sub1 >= 0 && !matches!(get(ctx.top, s.sub1), Some(r) if r.popup) {
        s.sub1 = -1;
    }
    if s.sub1 < 0 {
        s.sel_sub = -1;
        s.sel_leaf = -1;
        s.sub2 = -1;
        return;
    }
    if s.sub2 >= 0 && !matches!(get(ctx.sub, s.sub2), Some(r) if r.popup) {
        s.sub2 = -1;
    }
    if s.sub2 < 0 {
        s.sel_leaf = -1;
    }
}

/// Which keyboard level the state is on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Top,
    Sub,
    Leaf,
}

fn level(st: &ContextNavState) -> Level {
    if st.sub1 < 0 {
        Level::Top
    } else if st.sub2 < 0 {
        Level::Sub
    } else {
        Level::Leaf
    }
}

/// Open the sub panel on top row `sel_top`, highlighting its first
/// selectable row.
fn open_sub1(s: &mut ContextNavState, ctx: &ContextNavCtx) {
    let Some(row) = get(ctx.top, s.sel_top) else {
        return;
    };
    // the desktop UI: a disabled ToolStripMenuItem never expands its
    // dropdown (same guard as menu_nav/popup_nav). A popup whose
    // children are all disabled/separators still opens
    // (sub_first == -1, no highlight inside) like it does on hover.
    if !row.selectable || !row.popup {
        return;
    }
    s.sub1 = s.sel_top;
    s.sel_sub = row.sub_first;
    s.sel_leaf = -1;
    s.sub2 = -1;
}

/// Open the leaf popup on sub row `sel_sub`.
fn open_sub2(s: &mut ContextNavState, ctx: &ContextNavCtx) {
    let Some(row) = get(ctx.sub, s.sel_sub) else {
        return;
    };
    if !row.selectable || !row.popup {
        return;
    }
    s.sub2 = s.sel_sub;
    s.sel_leaf = row.sub_first;
}

/// Enter/Right on a row: popup rows open their submenu, leaf rows with
/// an action activate. Returns the action to fire, if any.
fn enter_row(s: &mut ContextNavState, ctx: &ContextNavCtx, lvl: Level) -> Option<String> {
    match lvl {
        Level::Top => {
            let row = get(ctx.top, s.sel_top);
            match row {
                Some(r) if r.selectable && r.popup => {
                    open_sub1(s, ctx);
                    None
                }
                Some(r) if r.selectable && !r.action.is_empty() => Some(r.action.clone()),
                _ => None,
            }
        }
        Level::Sub => {
            let row = get(ctx.sub, s.sel_sub);
            match row {
                Some(r) if r.selectable && r.popup => {
                    open_sub2(s, ctx);
                    None
                }
                Some(r) if r.selectable && !r.action.is_empty() => Some(r.action.clone()),
                _ => None,
            }
        }
        Level::Leaf => {
            let row = get(ctx.leaf, s.sel_leaf);
            match row {
                Some(r) if r.selectable && !r.action.is_empty() => Some(r.action.clone()),
                _ => None,
            }
        }
    }
}

/// Reset all selection/popup state (menu closed or item activated).
fn reset(s: &mut ContextNavState) {
    *s = ContextNavState::default();
}

/// Close the innermost popup only (the desktop UI Esc/Left inside a submenu).
/// Returns `false` when nothing was open — the caller then dismisses
/// the whole menu.
fn close_innermost(s: &mut ContextNavState) -> bool {
    if s.sub2 >= 0 {
        s.sub2 = -1;
        s.sel_leaf = -1;
        true
    } else if s.sub1 >= 0 {
        s.sub1 = -1;
        s.sel_sub = -1;
        s.sel_leaf = -1;
        s.sub2 = -1;
        true
    } else {
        false
    }
}

/// Left arrow: close the innermost popup; at the top level a context
/// menu has no parent, so Left dismisses it (the desktop UI behaviour).
fn left_key(s: &mut ContextNavState, lvl: Level) -> bool {
    match lvl {
        Level::Top => true, // dismiss
        Level::Sub | Level::Leaf => {
            close_innermost(s);
            false
        }
    }
}

/// Right arrow: open the highlighted row's popup. Leaf rows have no
/// popup — Right does nothing (a context menu never cycles menus).
fn right_key(s: &mut ContextNavState, ctx: &ContextNavCtx, lvl: Level) {
    match lvl {
        Level::Top => {
            let row = get(ctx.top, s.sel_top);
            if let Some(r) = row {
                if r.selectable && r.popup {
                    open_sub1(s, ctx);
                }
            }
        }
        Level::Sub => {
            let row = get(ctx.sub, s.sel_sub);
            if let Some(r) = row {
                if r.selectable && r.popup {
                    open_sub2(s, ctx);
                }
            }
        }
        Level::Leaf => {}
    }
}

/// Rows + selection slot for the current level.
fn level_rows<'a>(
    s: &'a mut ContextNavState,
    ctx: &'a ContextNavCtx,
    lvl: Level,
) -> (&'a [NavRow], &'a mut i32) {
    match lvl {
        Level::Top => (ctx.top, &mut s.sel_top),
        Level::Sub => (ctx.sub, &mut s.sel_sub),
        Level::Leaf => (ctx.leaf, &mut s.sel_leaf),
    }
}

/// Up/Down: move the level's highlight, skipping non-selectable rows.
/// No wrap at the ends; with no highlight yet, Down selects the first
/// selectable row and Up the last (the `ToolStripDropDown` rule).
fn vertical_key(s: &mut ContextNavState, ctx: &ContextNavCtx, lvl: Level, dir: i32) {
    let (rows, sel) = level_rows(s, ctx, lvl);
    *sel = vertical_step(rows, *sel, dir);
}

/// Home/End: jump the level's highlight to its first/last selectable row.
fn edge_key(s: &mut ContextNavState, ctx: &ContextNavCtx, lvl: Level, first: bool) {
    let (rows, sel) = level_rows(s, ctx, lvl);
    // Unconditional: a level with no selectable row clears a stale
    // highlight instead of leaving it pinned.
    *sel = edge_sel(rows, first);
}

/// PageUp/PageDown: move the level's highlight a page of selectable rows.
fn page_key(s: &mut ContextNavState, ctx: &ContextNavCtx, lvl: Level, dir: i32) {
    let (rows, sel) = level_rows(s, ctx, lvl);
    *sel = page_step(rows, *sel, dir);
}

/// Advance the context-menu navigation state machine by one key press.
/// `key` is a `menu_nav::NavKey`; Alt/F10 are ignored (menu-strip only).
pub fn nav_key(st: &ContextNavState, key: NavKey, ctx: &ContextNavCtx) -> ContextNavResult {
    let mut s = st.clone();
    sanitize(&mut s, ctx);
    let mut activate = None;
    let mut dismiss = false;
    let lvl = level(&s);

    match key {
        NavKey::Esc => {
            if !close_innermost(&mut s) {
                reset(&mut s);
                dismiss = true;
            }
        }
        NavKey::Enter | NavKey::Space => {
            // Enter/Space on a leaf fires its action and closes the menu;
            // on a popup row it opens the submenu (same as Right).
            // A Space during a live type-ahead search never reaches
            // here — the shell routes it into the buffer
            // (`extend_with_space`) so it crosses a label blank.
            if let Some(action) = enter_row(&mut s, ctx, lvl) {
                activate = Some(action);
                reset(&mut s);
                dismiss = true;
            }
        }
        NavKey::Up => vertical_key(&mut s, ctx, lvl, -1),
        NavKey::Down => vertical_key(&mut s, ctx, lvl, 1),
        NavKey::Home | NavKey::End => edge_key(&mut s, ctx, lvl, key == NavKey::Home),
        NavKey::PageUp | NavKey::PageDown => page_key(
            &mut s,
            ctx,
            lvl,
            if key == NavKey::PageDown { 1 } else { -1 },
        ),
        NavKey::Left => {
            if left_key(&mut s, lvl) {
                reset(&mut s);
                dismiss = true;
            }
        }
        NavKey::Right => right_key(&mut s, ctx, lvl),
        NavKey::Alt | NavKey::F10 => {}
    }

    ContextNavResult {
        state: s,
        activate,
        dismiss,
    }
}

/// Index of the next selectable row whose `text` starts with `needle`
/// (already in `fold_type_ahead_text` form), searching AFTER `from`
/// and wrapping (an extended needle stays on `from` while it still
/// matches) — the desktop UI menu/dropdown incremental search
/// cycles. -1 when none. `extend` is whether the needle as typed
/// had more than one unit (see `type_ahead_is_extended`).
fn type_match(rows: &[NavRow], needle: &str, from: i32, extend: bool) -> i32 {
    let n = rows.len() as i32;
    if n == 0 {
        return -1;
    }
    // `from` can be stale when the row set shrank under an open menu —
    // an out-of-range index would make `rem_euclid` start the search at
    // an arbitrary row. Same guard as `step`: search from the top.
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

/// Context-menu incremental search (the desktop UI `ToolStripMenuItem`
/// type-ahead). `needle` is the caller's accumulated buffer; matching
/// is case-insensitive (lowered here, so callers need not pre-lower —
/// the shared buffer keeps the typed case).
/// Only moves the highlight — a matched row with a popup does NOT
/// auto-open its submenu (same as arrow-key navigation, which requires
/// Right/Enter to descend).
pub fn type_ahead(st: &ContextNavState, needle: &str, ctx: &ContextNavCtx) -> ContextNavState {
    let mut s = st.clone();
    if needle.is_empty() {
        return s;
    }
    sanitize(&mut s, ctx);
    let extend = type_ahead_is_extended(needle);
    let needle = &fold_type_ahead_text(needle);
    match level(&s) {
        Level::Top => {
            let hit = type_match(ctx.top, needle, s.sel_top, extend);
            if hit >= 0 {
                s.sel_top = hit;
                s.sel_sub = -1;
                s.sel_leaf = -1;
                s.sub1 = -1;
                s.sub2 = -1;
            } else if !sel_valid(ctx.top, s.sel_top) {
                // No match keeps a valid highlight, but a stale one
                // (row removed/disabled under the open menu) clears.
                s.sel_top = -1;
            }
        }
        Level::Sub => {
            let hit = type_match(ctx.sub, needle, s.sel_sub, extend);
            if hit >= 0 {
                s.sel_sub = hit;
                s.sel_leaf = -1;
                s.sub2 = -1;
            } else if !sel_valid(ctx.sub, s.sel_sub) {
                s.sel_sub = -1;
            }
        }
        Level::Leaf => {
            let hit = type_match(ctx.leaf, needle, s.sel_leaf, extend);
            if hit >= 0 {
                s.sel_leaf = hit;
            } else if !sel_valid(ctx.leaf, s.sel_leaf) {
                s.sel_leaf = -1;
            }
        }
    }
    s
}

// ---- NavRow builders (generated Slint structs -> pure data) -----------

fn first_sel_idx(count: usize, selectable: impl Fn(usize) -> bool) -> i32 {
    (0..count)
        .find(|&i| selectable(i))
        .map(|i| i as i32)
        .unwrap_or(-1)
}

/// `ContextMenuItem` rows — the top level. `children` are
/// `ContextMenuSubItem`s; `sub_first` is the first selectable row of
/// that popup.
pub fn top_rows(items: &ModelRc<SlintItem>) -> Vec<NavRow> {
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|n| {
            let sub_first = if n.children.row_count() > 0 {
                first_sel_idx(n.children.row_count(), |i| {
                    n.children
                        .row_data(i)
                        .map(|c| !c.separator && c.enabled)
                        .unwrap_or(false)
                })
            } else {
                -1
            };
            NavRow {
                selectable: !n.separator && n.enabled,
                popup: n.children.row_count() > 0,
                sub_first,
                action: n.action.to_string(),
                kind: 0,
                text: n.label.to_string(),
            }
        })
        .collect()
}

/// `ContextMenuSubItem` rows — children of an open top-level row.
/// `children` are `ContextMenuLeaf`s.
pub fn sub_rows(items: &ModelRc<SlintSubItem>) -> Vec<NavRow> {
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|n| {
            let sub_first = if n.children.row_count() > 0 {
                first_sel_idx(n.children.row_count(), |i| {
                    n.children
                        .row_data(i)
                        .map(|c| !c.separator && c.enabled)
                        .unwrap_or(false)
                })
            } else {
                -1
            };
            NavRow {
                selectable: !n.separator && n.enabled,
                popup: n.children.row_count() > 0,
                sub_first,
                action: n.action.to_string(),
                kind: 0,
                text: n.label.to_string(),
            }
        })
        .collect()
}

/// `ContextMenuLeaf` rows — grandchildren of a sub row. No children.
pub fn leaf_rows(items: &ModelRc<SlintLeaf>) -> Vec<NavRow> {
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|n| NavRow {
            selectable: !n.separator && n.enabled,
            popup: false,
            sub_first: -1,
            action: n.action.to_string(),
            kind: 0,
            text: n.label.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(selectable: bool, popup: bool, sub_first: i32, action: &str) -> NavRow {
        NavRow {
            selectable,
            popup,
            sub_first,
            action: action.to_string(),
            kind: 0,
            text: String::new(),
        }
    }

    /// Top level shaped like BuildContextMenu: leaf, sep, popup(Insert),
    /// leaf, leaf.
    fn top() -> Vec<NavRow> {
        vec![
            row(true, false, -1, "edit.edit-selected"),
            row(false, false, -1, ""), // separator
            row(true, true, 0, ""),    // Insert -> sub level
            row(true, false, -1, "edit.select-all"),
            row(true, false, -1, "edit.delete-selected"),
        ]
    }

    fn sub() -> Vec<NavRow> {
        vec![
            row(true, false, -1, "MouseCommand"),
            row(false, false, -1, ""), // separator
            row(true, true, 1, ""),    // group -> leaf level
        ]
    }

    fn leaf() -> Vec<NavRow> {
        vec![
            row(true, false, -1, "l0"),
            row(false, false, -1, ""),
            row(true, false, -1, "ENDIF"),
        ]
    }

    fn ctx<'a>(top: &'a [NavRow], sub: &'a [NavRow], leaf: &'a [NavRow]) -> ContextNavCtx<'a> {
        ContextNavCtx { top, sub, leaf }
    }

    #[test]
    fn down_from_nothing_selects_first_and_skips_separator() {
        let st = ContextNavState::default();
        let t = top();
        let s = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Down, &ctx(&t, &s, &l));
        assert_eq!(res.state.sel_top, 0);
        // Up from 0 has nowhere to go (no wrap).
        let res = nav_key(&res.state, NavKey::Up, &ctx(&t, &s, &l));
        assert_eq!(res.state.sel_top, 0);
        // Down crosses the separator at index 1 to the Insert row.
        let res = nav_key(&res.state, NavKey::Down, &ctx(&t, &s, &l));
        assert_eq!(res.state.sel_top, 2);
    }

    #[test]
    fn right_opens_submenu_and_enter_descends() {
        let st = ContextNavState {
            sel_top: 2,
            ..Default::default()
        };
        let t = top();
        let s = sub();
        let l = leaf();
        let res = nav_key(&st, NavKey::Right, &ctx(&t, &s, &l));
        assert_eq!(res.state.sub1, 2);
        assert_eq!(res.state.sel_sub, 0);
        assert_eq!(res.state.sub2, -1);
        // Enter on sub row 2 (popup, sub_first=1) opens the leaf popup.
        let st2 = ContextNavState {
            sel_top: 2,
            sel_sub: 2,
            sub1: 2,
            ..Default::default()
        };
        let res = nav_key(&st2, NavKey::Enter, &ctx(&t, &s, &l));
        assert_eq!(res.state.sub2, 2);
        assert_eq!(res.state.sel_leaf, 1);
        assert!(res.activate.is_none());
        assert!(!res.dismiss);
    }

    #[test]
    fn enter_on_leaf_activates_and_dismisses() {
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        let t = top();
        let s = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Enter, &ctx(&t, &s, &l));
        assert_eq!(res.activate.as_deref(), Some("edit.edit-selected"));
        assert!(res.dismiss);
        assert_eq!(res.state, ContextNavState::default());
    }

    #[test]
    fn enter_on_deep_leaf_activates() {
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 2,
            sel_leaf: 2,
            sub1: 2,
            sub2: 2,
        };
        let t = top();
        let s = sub();
        let l = leaf();
        let res = nav_key(&st, NavKey::Enter, &ctx(&t, &s, &l));
        assert_eq!(res.activate.as_deref(), Some("ENDIF"));
        assert!(res.dismiss);
    }

    #[test]
    fn esc_closes_innermost_first_then_dismisses() {
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 2,
            sel_leaf: 1,
            sub1: 2,
            sub2: 2,
        };
        let t = top();
        let s = sub();
        let l = leaf();
        let c = ctx(&t, &s, &l);
        // Esc at leaf level closes only sub2.
        let res = nav_key(&st, NavKey::Esc, &c);
        assert_eq!(res.state.sub2, -1);
        assert_eq!(res.state.sel_leaf, -1);
        assert_eq!(res.state.sub1, 2);
        assert!(!res.dismiss);
        // Esc at sub level closes sub1 -> back to top.
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_sub, -1);
        assert_eq!(res.state.sel_top, 2);
        assert!(!res.dismiss);
        // Esc at top level dismisses the whole menu.
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert!(res.dismiss);
        assert_eq!(res.state, ContextNavState::default());
    }

    #[test]
    fn left_closes_popup_then_dismisses_at_top() {
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 0,
            sub1: 2,
            ..Default::default()
        };
        let t = top();
        let s = sub();
        let l = vec![];
        let c = ctx(&t, &s, &l);
        // Left inside the sub panel closes it, keeps top highlight.
        let res = nav_key(&st, NavKey::Left, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_top, 2);
        assert!(!res.dismiss);
        // Left at the top level dismisses (no parent menu to return to).
        let res = nav_key(&res.state, NavKey::Left, &c);
        assert!(res.dismiss);
    }

    #[test]
    fn right_on_leaf_does_nothing() {
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        let t = top();
        let s = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Right, &ctx(&t, &s, &l));
        assert_eq!(res.state, st);
        assert!(!res.dismiss);
        assert!(res.activate.is_none());
    }

    #[test]
    fn enter_on_separator_does_nothing() {
        let st = ContextNavState {
            sel_top: 1,
            ..Default::default()
        };
        let t = top();
        let s = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Enter, &ctx(&t, &s, &l));
        assert!(res.activate.is_none());
        assert!(!res.dismiss);
        assert_eq!(res.state.sel_top, 1);
    }

    #[test]
    fn vertical_inside_open_submenu_moves_sub_selection() {
        // Once a popup is open, Up/Down navigate INSIDE it (the desktop UI:
        // the submenu owns the arrows until Left closes it).
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 0,
            sub1: 2,
            ..Default::default()
        };
        let t = top();
        let s = sub();
        let l = vec![];
        let c = ctx(&t, &s, &l);
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_sub, 2); // skips separator at 1
        assert_eq!(res.state.sel_top, 2); // parent highlight unchanged
    }

    #[test]
    fn type_ahead_on_top_moves_highlight_without_opening() {
        let mut t = top();
        for (i, r) in t.iter_mut().enumerate() {
            r.text = ["Edit", "", "Insert", "Select all", "Delete"][i].to_string();
        }
        let st = ContextNavState::default();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        // "d" wraps to "Delete" at index 4.
        let ns = type_ahead(&st, "d", &c);
        assert_eq!(ns.sel_top, 4);
        assert_eq!(ns.sub1, -1);
        // "del" still matches index 4.
        let ns = type_ahead(&ns, "del", &c);
        assert_eq!(ns.sel_top, 4);
    }

    #[test]
    fn type_ahead_extending_prefix_stays_on_match() {
        // Same extend-prefix rule as the command list / menu strip:
        // "s" -> "sa" stays on Save instead of ping-ponging to
        // "Save as..."; a fresh single char still cycles.
        let mut t = top();
        for (i, r) in t.iter_mut().enumerate() {
            r.text = ["Save", "Save as...", "Select all", "Delete", "Exit"][i].to_string();
            r.selectable = true;
        }
        let st = ContextNavState::default();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        let ns = type_ahead(&st, "s", &c);
        assert_eq!(ns.sel_top, 0);
        let ns = type_ahead(&ns, "sa", &c);
        assert_eq!(ns.sel_top, 0);
        let ns = type_ahead(&ns, "s", &c);
        assert_eq!(ns.sel_top, 1);
    }

    #[test]
    fn type_ahead_unicode_uppercase_needle_matches_and_cycles() {
        // The shared buffer keeps the typed case (Shift+letter,
        // IME-committed syllables), so matching must fold case here
        // like `menu_nav` — an uppercase/accented needle is not a
        // dead search.
        let mut t = top();
        for (i, r) in t.iter_mut().enumerate() {
            r.text = ["Đóng", "Đổi tên", "İstanbul", "İzmir", "Istanbul"][i].to_string();
            r.selectable = true;
        }
        let st = ContextNavState::default();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        let ns = type_ahead(&st, "Đ", &c);
        assert_eq!(ns.sel_top, 0);
        // Extended prefix stays on the match.
        let ns = type_ahead(&ns, "ĐỔ", &c);
        assert_eq!(ns.sel_top, 1);
        // A single char whose lowercase expands (İ -> i + combining
        // dot) still counts as a fresh search, so repeating it
        // cycles instead of sticking on the first match.
        let ns = type_ahead(&st, "İ", &c);
        assert_eq!(ns.sel_top, 2);
        let ns = type_ahead(&ns, "İ", &c);
        assert_eq!(ns.sel_top, 3);
        // Plain "I" folds to "i", which also prefixes the lowered
        // İ rows (i + combining dot) — same as `menu_nav` — so it
        // lands on the first of them and cycles through to Istanbul.
        let ns = type_ahead(&st, "I", &c);
        assert_eq!(ns.sel_top, 2);
        let ns = type_ahead(&ns, "I", &c);
        assert_eq!(ns.sel_top, 3);
        let ns = type_ahead(&ns, "I", &c);
        assert_eq!(ns.sel_top, 4);
    }

    #[test]
    fn type_ahead_space_separators_fold_on_both_sides() {
        // Static labels spell blanks with a plain Space; a typed
        // separator (NBSP and friends) is the same blank, and a
        // label carrying one matches a plain-Space needle — the
        // shared fold with `menu_nav`, whose buffer feeds this
        // surface too.
        let mut t = top();
        for (i, r) in t.iter_mut().enumerate() {
            r.text = ["Save", "Save as...", "Select\u{00a0}all", "Delete", "Exit"][i].to_string();
            r.selectable = true;
        }
        let st = ContextNavState::default();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        assert_eq!(type_ahead(&st, "save\u{00a0}as", &c).sel_top, 1);
        assert_eq!(type_ahead(&st, "select all", &c).sel_top, 2);
        assert_eq!(type_ahead(&st, "select\u{3000}all", &c).sel_top, 2);
    }

    #[test]
    fn type_ahead_matches_decomposed_and_precomposed_on_both_sides() {
        // Same shared fold as `menu_nav`: a decomposed needle
        // reaches a precomposed label and the reverse, including
        // Vietnamese stacked marks.
        let mut t = top();
        for (i, r) in t.iter_mut().enumerate() {
            r.text = [
                "ti\u{1ebf}ng",
                "tie\u{302}\u{301}ng2",
                "Delete",
                "Exit",
                "Save",
            ][i]
                .to_string();
            r.selectable = true;
        }
        let st = ContextNavState::default();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        assert_eq!(type_ahead(&st, "tie\u{302}\u{301}", &c).sel_top, 0);
        assert_eq!(type_ahead(&st, "ti\u{1ebf}ng2", &c).sel_top, 1);
    }

    #[test]
    fn type_ahead_no_match_keeps_state() {
        // A VALID highlight survives a no-match search (a stale one
        // clears — see type_ahead_no_match_clears_stale_highlight).
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        let t = top();
        let s = vec![];
        let l = vec![];
        let ns = type_ahead(&st, "zzz", &ctx(&t, &s, &l));
        assert_eq!(ns, st);
    }

    #[test]
    fn type_ahead_inside_submenu() {
        let mut s = sub();
        s[0].text = "Mouse command...".to_string();
        s[2].text = "\"IF\" conditional statements".to_string();
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 0,
            sub1: 2,
            ..Default::default()
        };
        let t = top();
        let l = vec![];
        let c = ctx(&t, &s, &l);
        // 'i' does NOT match `"IF" ...` — the quote is part of the
        // displayed text, so the literal prefix starts with '"'.
        let ns = type_ahead(&st, "i", &c);
        assert_eq!(ns.sel_sub, 0);
        // '"' matches index 2 ("\"IF\" conditional statements").
        let ns = type_ahead(&ns, "\"", &c);
        assert_eq!(ns.sel_sub, 2);
        assert_eq!(ns.sub2, -1);
    }

    #[test]
    fn alt_and_f10_are_ignored() {
        let st = ContextNavState {
            sel_top: 3,
            ..Default::default()
        };
        let t = top();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        for k in [NavKey::Alt, NavKey::F10] {
            let res = nav_key(&st, k, &c);
            assert_eq!(res.state, st);
            assert!(!res.dismiss);
            assert!(res.activate.is_none());
        }
    }

    #[test]
    fn up_from_no_selection_lands_on_last_row() {
        // the desktop UI ToolStripDropDown: Up with no highlight selects the
        // LAST selectable row.
        let st = ContextNavState::default();
        let t = top();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        let res = nav_key(&st, NavKey::Up, &c);
        assert_eq!(res.state.sel_top, 4); // last selectable in top()
                                          // Down from -1 still selects the first selectable row.
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_top, 0);
    }

    #[test]
    fn home_end_page_and_space_keys() {
        let t = top();
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        // Home/End jump to the level's selectable edges (top(): 0..4,
        // index 1 is a separator).
        let st = ContextNavState {
            sel_top: 2,
            ..Default::default()
        };
        assert_eq!(nav_key(&st, NavKey::Home, &c).state.sel_top, 0);
        assert_eq!(nav_key(&st, NavKey::End, &c).state.sel_top, 4);
        // PageDown from 0 reaches the last selectable row (fewer than
        // PAGE_ROWS selectable rows exist).
        let st0 = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        assert_eq!(nav_key(&st0, NavKey::PageDown, &c).state.sel_top, 4);
        assert_eq!(nav_key(&st0, NavKey::PageUp, &c).state.sel_top, 0);
        // Space activates the highlighted row like Enter.
        let res = nav_key(&st0, NavKey::Space, &c);
        assert_eq!(res.activate.as_deref(), Some("edit.edit-selected"));
        assert!(res.dismiss);
    }

    #[test]
    fn stale_selection_recovers_when_row_set_shrinks() {
        // The context menu can rebuild (e.g. after deleting the
        // selected macro) while a popup stays open — `step` clamps an
        // out-of-range `from` to -1 so Down lands on the first
        // selectable row instead of pinning the highlight forever.
        let t = vec![row(true, false, -1, "a"), row(true, false, -1, "b")];
        let s = vec![];
        let l = vec![];
        let c = ctx(&t, &s, &l);
        let st = ContextNavState {
            sel_top: 4, // stale: top level now has only 2 rows
            ..Default::default()
        };
        // Down from the stale index -> first selectable row.
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_top, 0);
        // Up from the stale index -> last selectable row.
        let res = nav_key(&st, NavKey::Up, &c);
        assert_eq!(res.state.sel_top, 1);
        // Enter on the still-stale index: `get` returns None, so no
        // activation and no dismiss — no panic, no phantom fire.
        let res = nav_key(&st, NavKey::Enter, &c);
        assert!(res.activate.is_none());
        assert!(!res.dismiss);
        assert_eq!(res.state.sel_top, 4);
        // Once re-highlighted, Enter activates the landed row.
        let st_fixed = ContextNavState {
            sel_top: 1,
            ..Default::default()
        };
        let res = nav_key(&st_fixed, NavKey::Enter, &c);
        assert_eq!(res.activate.as_deref(), Some("b"));
        assert!(res.dismiss);
    }

    #[test]
    fn disabled_popup_row_never_opens_submenu() {
        // Mirror menu_nav/popup_nav: a disabled popup row must not
        // expand on Enter/Right even if a stale selection lands on it
        // (the desktop UI disabled ToolStripMenuItem never expands).
        let t = vec![
            row(true, false, -1, "a"),
            row(false, true, 0, ""), // disabled Insert-style popup row
            row(true, false, -1, "c"),
        ];
        let s = sub();
        let l = leaf();
        let c = ctx(&t, &s, &l);
        let st = ContextNavState {
            sel_top: 1,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Enter, &c);
        assert!(res.activate.is_none());
        assert!(!res.dismiss);
        assert_eq!(res.state.sub1, -1);
        let res = nav_key(&st, NavKey::Right, &c);
        assert_eq!(res.state.sub1, -1);
        // Same guard one level down: disabled sub popup row.
        let t2 = top();
        let s2 = vec![row(true, false, -1, "m0"), row(false, true, 1, "")];
        let st2 = ContextNavState {
            sel_top: 2,
            sel_sub: 1,
            sub1: 2,
            ..Default::default()
        };
        let c2 = ctx(&t2, &s2, &l);
        let res = nav_key(&st2, NavKey::Enter, &c2);
        assert_eq!(res.state.sub2, -1);
        let res = nav_key(&st2, NavKey::Right, &c2);
        assert_eq!(res.state.sub2, -1);
    }

    #[test]
    fn stale_sub_selection_recovers_when_popup_shrinks() {
        // Same clamp on the sub level: `sel_sub` out of range after the
        // sub popup shrank must re-land on a selectable row.
        let t = top();
        let s = vec![row(true, false, -1, "m0")];
        let l = vec![];
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 2, // stale: sub level now has a single row
            sub1: 2,
            ..Default::default()
        };
        let c = ctx(&t, &s, &l);
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_sub, 0);
        let res = nav_key(&st, NavKey::Up, &c);
        assert_eq!(res.state.sel_sub, 0);
    }

    #[test]
    fn stale_nonselectable_highlight_clears_instead_of_pinning() {
        // Highlight left on a separator/disabled row with no selectable
        // row beyond it: the move key must clear it to -1 (next press
        // starts from an edge), not pin it where Enter can never fire.
        // Same rule as menu_nav/popup_nav.
        let e: Vec<NavRow> = vec![];
        let t = vec![row(true, false, -1, "a"), row(false, false, -1, "")];
        let st = ContextNavState {
            sel_top: 1,
            ..Default::default()
        };
        assert_eq!(
            nav_key(&st, NavKey::Down, &ctx(&t, &e, &e)).state.sel_top,
            -1
        );
        let t = vec![row(false, false, -1, ""), row(true, false, -1, "b")];
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        assert_eq!(nav_key(&st, NavKey::Up, &ctx(&t, &e, &e)).state.sel_top, -1);
        // All-disabled level: every move key clears the stale highlight.
        let t = vec![row(false, false, -1, ""), row(false, false, -1, "")];
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        for k in [
            NavKey::Down,
            NavKey::Up,
            NavKey::Home,
            NavKey::End,
            NavKey::PageDown,
            NavKey::PageUp,
        ] {
            assert_eq!(nav_key(&st, k, &ctx(&t, &e, &e)).state.sel_top, -1, "{k:?}");
        }
        // A valid highlight at the level's end still stays (no wrap).
        let t = top();
        let st = ContextNavState {
            sel_top: 4,
            ..Default::default()
        };
        assert_eq!(
            nav_key(&st, NavKey::Down, &ctx(&t, &e, &e)).state.sel_top,
            4
        );
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        assert_eq!(nav_key(&st, NavKey::Up, &ctx(&t, &e, &e)).state.sel_top, 0);
    }

    #[test]
    fn page_keys_recover_from_stale_selection_without_paging_further() {
        // Stale index past the shrunken row set: the recovery landing
        // (first/last selectable) is the whole move — PageDown must
        // not continue a further page from there.
        let t: Vec<NavRow> = (0..15).map(|_| row(true, false, -1, "x")).collect();
        let e: Vec<NavRow> = vec![];
        let st = ContextNavState {
            sel_top: 99,
            ..Default::default()
        };
        assert_eq!(
            nav_key(&st, NavKey::PageDown, &ctx(&t, &e, &e))
                .state
                .sel_top,
            0
        );
        assert_eq!(
            nav_key(&st, NavKey::PageUp, &ctx(&t, &e, &e)).state.sel_top,
            14
        );
        // From no highlight the same edge rule applies.
        let st = ContextNavState::default();
        assert_eq!(
            nav_key(&st, NavKey::PageDown, &ctx(&t, &e, &e))
                .state
                .sel_top,
            0
        );
        assert_eq!(
            nav_key(&st, NavKey::PageUp, &ctx(&t, &e, &e)).state.sel_top,
            14
        );
    }

    #[test]
    fn stale_submenu_indices_collapse_to_parent_level() {
        // sub1 naming a leaf row (or out of range) is not an open
        // popup: arrows act on the top level again instead of being
        // trapped in an empty level, and Esc dismisses outright.
        let t = top();
        let e: Vec<NavRow> = vec![];
        let st = ContextNavState {
            sel_top: 0,
            sel_sub: 0,
            sub1: 0,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Down, &ctx(&t, &e, &e));
        assert_eq!(res.state.sel_top, 2); // skips separator at 1
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_sub, -1);
        let st = ContextNavState {
            sel_top: 0,
            sub1: 99,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Esc, &ctx(&t, &e, &e));
        assert!(res.dismiss);
        assert_eq!(res.state, ContextNavState::default());
        // sub2 naming a leaf sub row collapses to the sub level only.
        let s = sub();
        let st = ContextNavState {
            sel_top: 2,
            sel_sub: 0,
            sel_leaf: 0,
            sub1: 2,
            sub2: 0,
        };
        let res = nav_key(&st, NavKey::Down, &ctx(&t, &s, &e));
        assert_eq!(res.state.sel_sub, 2); // skips separator at 1
        assert_eq!(res.state.sub1, 2);
        assert_eq!(res.state.sub2, -1);
        assert_eq!(res.state.sel_leaf, -1);
    }

    #[test]
    fn all_disabled_popup_still_opens_from_keyboard() {
        // Hover opens a submenu whose children are all
        // disabled/separators; Right/Enter must too (no highlight
        // inside), instead of leaving the row keyboard-dead.
        let t = vec![row(true, true, -1, ""), row(true, false, -1, "b")];
        let s = vec![row(false, false, -1, ""), row(false, true, -1, "")];
        let l = vec![row(false, false, -1, "")];
        let c = ctx(&t, &s, &l);
        let st = ContextNavState {
            sel_top: 0,
            ..Default::default()
        };
        for k in [NavKey::Right, NavKey::Enter, NavKey::Space] {
            let res = nav_key(&st, k, &c);
            assert_eq!(res.state.sub1, 0, "{k:?}");
            assert_eq!(res.state.sel_sub, -1, "{k:?}");
            assert!(!res.dismiss && res.activate.is_none(), "{k:?}");
        }
        // Down inside the all-disabled popup keeps "none"; Esc then
        // closes only the popup, not the whole menu.
        let st = ContextNavState {
            sel_top: 0,
            sub1: 0,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_sub, -1);
        assert_eq!(res.state.sub1, 0);
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert_eq!(res.state.sub1, -1);
        assert!(!res.dismiss);
    }

    #[test]
    fn type_ahead_no_match_clears_stale_highlight() {
        // No match keeps a valid highlight (pinned above) but clears
        // a stale one on a separator instead of writing it back.
        let t = top();
        let e: Vec<NavRow> = vec![];
        let st = ContextNavState {
            sel_top: 1,
            ..Default::default()
        }; // separator
        assert_eq!(type_ahead(&st, "zzz", &ctx(&t, &e, &e)).sel_top, -1);
        // A match from a stale highlight still lands normally.
        let mut t = top();
        t[4].text = "Delete".to_string();
        assert_eq!(type_ahead(&st, "d", &ctx(&t, &e, &e)).sel_top, 4);
    }
}
