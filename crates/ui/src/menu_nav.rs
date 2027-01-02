//! the desktop UI `menuStrip1` keyboard navigation — the state machine behind
//! `MainWindow.menu-nav-keythe specificationmenuStrip1` Alt handling +
//! `ToolStripMenuItem` dropdown arrow/Enter/Esc behaviour).
//!
//! .slint cannot iterate a model (no loops in expressions, recursion is
//! rejected as a binding loop), so the "next selectable row" scan lives
//! here in Rust where the resolved `menu-items-*` trees are readable.
//! The `.slint` side only routes keys and renders the `menu-sel-*` /
//! `menu-sub*` state this module computes.
//!
//! Level model (mirrors the panel stack in `menu_strip.slint`):
//!   Title  — the 7 strip titles while `open_index < 0` (menu mode)
//!   Drop   — `MenuDropPanel` rows (`menu-sel-drop`)
//!   Sub1   — the open `MenuMidPanel`/`MenuRecentPanel` rows
//!            (`menu-sel-mid`; recent rows are just popup-less leaves)
//!   Leaf   — the open `MenuLeafPanel` rows (`menu-sel-leaf`)
//!
//! `sub1`/`sub2` are the open popup row indices (drop->sub1, mid->sub2).
//! Selection never lands on `sep`, `visible:false` or `enabled:false`
//! rows — the desktop UI skips them entirely.

use crate::{MenuLeafItem, MenuNode1, MenuNode2};
use slint::{Model, ModelRc};

/// Number of top-level titles (File..Help) — `MenuStrip.titles`.
pub const TITLES: usize = 7;

/// Title labels for type-ahead on the menu bar — keep in sync with
/// `menu_strip.slint` `MenuStrip.titles`.
pub const TITLES_TEXT: [&str; TITLES] =
    ["File", "Edit", "View", "Insert", "Actions", "Tools", "Help"];

/// Navigation keys forwarded by `main_window.slint` `kb.key-pressed`.
/// Codes are part of the .slint/Rust contract — keep in sync with the
/// `menu-nav-key(...)` call sites there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NavKey {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Esc,
    /// Bare Alt release (no chord in between) — toggles menu mode
    /// (the desktop UI `menuStrip1`).
    Alt,
    /// F10 — same menu-mode toggle as Alt in the desktop UI.
    F10,
    /// Home — first selectable row (the desktop UI ToolStripDropDown).
    Home,
    /// End — last selectable row.
    End,
    /// PageUp — highlight up one page of selectable rows.
    PageUp,
    /// PageDown — highlight down one page of selectable rows.
    PageDown,
    /// Space — activates the highlighted row like Enter (the desktop UI menus),
    /// unless a type-ahead search is live: the shell then feeds it to
    /// [`TypeAheadBuffer::extend_with_space`] first so it crosses the
    /// blank inside a label ("Play from cursor") instead of firing
    /// the highlighted row mid-search.
    Space,
}

/// Rows a PageUp/PageDown moves the highlight by. the desktop UI pages by the
/// dropdown's visible item count; this implementation has no viewport model for the
/// menu surfaces, so a fixed page approximates it.
pub const PAGE_ROWS: i32 = 10;

impl NavKey {
    pub fn from_code(code: i32) -> Option<NavKey> {
        Some(match code {
            0 => NavKey::Up,
            1 => NavKey::Down,
            2 => NavKey::Left,
            3 => NavKey::Right,
            4 => NavKey::Enter,
            5 => NavKey::Esc,
            6 => NavKey::Alt,
            7 => NavKey::F10,
            8 => NavKey::Home,
            9 => NavKey::End,
            10 => NavKey::PageUp,
            11 => NavKey::PageDown,
            12 => NavKey::Space,
            _ => return None,
        })
    }
}

/// One row's keyboard-nav descriptor. Built from the generated Slint
/// structs by the `*_rows` helpers below; `NavRow`s are pure data so the
/// state machine stays unit-testable without Slint models.
#[derive(Clone, Debug, PartialEq)]
pub struct NavRow {
    /// `visible && !sep && enabled` — the only rows selection/activation
    /// may land on (the desktop UI skips the rest entirely).
    pub selectable: bool,
    /// Row opens a submenu/popup on Right or Enter.
    pub popup: bool,
    /// First selectable row index inside the popup (-1 = none/leaf).
    pub sub_first: i32,
    /// Dispatch id fired on Enter (`""` = none); `kind` selects the
    /// `menu-action` (0) vs `insert-command` (1) callback.
    pub action: String,
    pub kind: i32,
    /// Item label for incremental search (type-ahead); `""` on
    /// separators. Matched case-insensitively as a prefix.
    pub text: String,
}

/// Mirror of the `MainWindow` `menu-*` properties. `-1` = "none" for
/// every index, matching the `.slint` property defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuNavState {
    /// Menu mode active (Alt toggled or kb-driven dropdown).
    pub menu_kb: bool,
    /// Open dropdown index, -1 = none (File..Help = 0..6).
    pub open_index: i32,
    /// Highlighted title while `open_index < 0`.
    pub sel_top: i32,
    pub sel_drop: i32,
    pub sel_mid: i32,
    pub sel_leaf: i32,
    /// Open popup row indices: drop->sub1 (mid/recent), mid->sub2 (leaf).
    pub sub1: i32,
    pub sub2: i32,
}

impl Default for MenuNavState {
    fn default() -> Self {
        MenuNavState {
            menu_kb: false,
            open_index: -1,
            sel_top: -1,
            sel_drop: -1,
            sel_mid: -1,
            sel_leaf: -1,
            sub1: -1,
            sub2: -1,
        }
    }
}

/// Row sets for the levels BELOW the current one. `menus` holds all
/// seven drop-level row sets so Left/Right/Down can retarget a different
/// top-level menu; `mid`/`leaf` describe the currently open sub1/sub2
/// popups (empty when closed).
pub struct NavCtx<'a> {
    pub menus: &'a [Vec<NavRow>],
    pub mid: &'a [NavRow],
    pub leaf: &'a [NavRow],
}

pub struct NavResult {
    pub state: MenuNavState,
    /// `(action, kind)` to dispatch through `menu-action` /
    /// `insert-command`, then close all menus.
    pub activate: Option<(String, i32)>,
}

/// First selectable row index, -1 when the level has none.
fn first_sel(rows: &[NavRow]) -> i32 {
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
/// on the last — the the desktop UI `ToolStripDropDown` rule.
fn step(rows: &[NavRow], from: i32, dir: i32) -> i32 {
    // `from` can go stale when the row set shrinks under an open menu
    // (File > Recent rebuilds) — an out-of-range index would otherwise
    // pin the highlight forever since the scan below returns -1.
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
/// pinning).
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
    for _ in 0..PAGE_ROWS {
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

/// Which keyboard level the state is on.
enum Level {
    Title,
    Drop,
    Sub1,
    Leaf,
}

fn level(st: &MenuNavState) -> Level {
    if st.open_index < 0 {
        Level::Title
    } else if st.sub1 < 0 {
        Level::Drop
    } else if st.sub2 < 0 {
        Level::Sub1
    } else {
        Level::Leaf
    }
}

/// Drop-level rows for top-level menu `idx` (clamped into 0..TITLES).
fn drop_rows_at<'a>(ctx: &'a NavCtx, idx: i32) -> &'a [NavRow] {
    let i = idx.clamp(0, TITLES as i32 - 1) as usize;
    ctx.menus.get(i).map(Vec::as_slice).unwrap_or(&[])
}

/// Drop state indices that no longer name anything on screen, so a
/// key press acts on the level the user can actually see. The row
/// sets rebuild under an open menu (recent files, enablement), and
/// the mirrored `.slint` indices can outlive what they pointed at:
/// a title/open index past the last menu would otherwise act on the
/// clamped row set of a dropdown that is not rendered, and a
/// sub1/sub2 past its parent rows (or on a row that no longer opens
/// a popup) would step an empty level or cycle the whole menu bar.
/// Selection indices inside a level are left alone here — the
/// vertical/page/type-ahead scans recover those.
fn sanitize(s: &mut MenuNavState, ctx: &NavCtx) {
    if s.sel_top < -1 || s.sel_top >= TITLES as i32 {
        s.sel_top = -1;
    }
    if s.open_index < -1 || s.open_index >= TITLES as i32 {
        s.open_index = -1;
    }
    if s.open_index < 0 {
        s.sel_drop = -1;
        s.sel_mid = -1;
        s.sel_leaf = -1;
        s.sub1 = -1;
        s.sub2 = -1;
        return;
    }
    if s.sub1 >= 0 && !matches!(get(drop_rows_at(ctx, s.open_index), s.sub1), Some(r) if r.popup) {
        s.sub1 = -1;
    }
    if s.sub1 < 0 {
        s.sel_mid = -1;
        s.sel_leaf = -1;
        s.sub2 = -1;
        return;
    }
    if s.sub2 >= 0 && !matches!(get(ctx.mid, s.sub2), Some(r) if r.popup) {
        s.sub2 = -1;
    }
    if s.sub2 < 0 {
        s.sel_leaf = -1;
    }
}

/// Open the dropdown for top-level menu `idx` with the first row
/// highlighted (the desktop UI selects the first item on keyboard open).
fn open_dropdown(s: &mut MenuNavState, ctx: &NavCtx, idx: i32) {
    s.open_index = idx;
    s.sel_top = idx;
    s.sel_drop = first_sel(drop_rows_at(ctx, idx));
    s.sel_mid = -1;
    s.sel_leaf = -1;
    s.sub1 = -1;
    s.sub2 = -1;
    s.menu_kb = true;
}

/// Cycle to the adjacent top-level dropdown (the desktop UI Left/Right on the
/// menu bar and inside a leaf-less popup). Wraps around like the desktop UI.
fn cycle_menu(s: &mut MenuNavState, ctx: &NavCtx, dir: i32) {
    let next = (s.open_index + dir).rem_euclid(TITLES as i32);
    open_dropdown(s, ctx, next);
}

/// Open the sub1 popup on drop row `sel_drop`, highlighting its first
/// selectable row.
fn open_sub1(s: &mut MenuNavState, ctx: &NavCtx) {
    let Some(row) = get(drop_rows_at(ctx, s.open_index), s.sel_drop) else {
        return;
    };
    // the desktop UI: a disabled ToolStripMenuItem never expands its dropdown.
    // A popup whose children are all disabled/invisible still opens
    // (sub_first == -1, no highlight inside) like it does on hover.
    if !row.selectable || !row.popup {
        return;
    }
    s.sub1 = s.sel_drop;
    s.sel_mid = row.sub_first;
    s.sel_leaf = -1;
    s.sub2 = -1;
}

/// Open the sub2 (leaf) popup on sub1 row `sel_mid`.
fn open_sub2(s: &mut MenuNavState, ctx: &NavCtx) {
    let Some(row) = get(ctx.mid, s.sel_mid) else {
        return;
    };
    if !row.selectable || !row.popup {
        return;
    }
    s.sub2 = s.sel_mid;
    s.sel_leaf = row.sub_first;
}

/// Enter/Right on a row: popup rows open their submenu, leaf rows with
/// an action activate. Returns the action to fire, if any.
fn enter_row(s: &mut MenuNavState, ctx: &NavCtx, lvl: Level) -> Option<(String, i32)> {
    match lvl {
        Level::Title => {
            let idx = if s.sel_top >= 0 { s.sel_top } else { 0 };
            open_dropdown(s, ctx, idx);
            None
        }
        Level::Drop => {
            let row = get(drop_rows_at(ctx, s.open_index), s.sel_drop);
            match row {
                Some(r) if r.selectable && r.popup => {
                    open_sub1(s, ctx);
                    None
                }
                Some(r) if r.selectable && !r.action.is_empty() => {
                    let act = (r.action.clone(), r.kind);
                    close_all(s);
                    Some(act)
                }
                _ => None,
            }
        }
        Level::Sub1 => {
            let row = get(ctx.mid, s.sel_mid);
            match row {
                Some(r) if r.selectable && r.popup => {
                    open_sub2(s, ctx);
                    None
                }
                Some(r) if r.selectable && !r.action.is_empty() => {
                    let act = (r.action.clone(), r.kind);
                    close_all(s);
                    Some(act)
                }
                _ => None,
            }
        }
        Level::Leaf => {
            let row = get(ctx.leaf, s.sel_leaf);
            match row {
                Some(r) if r.selectable && !r.action.is_empty() => {
                    let act = (r.action.clone(), r.kind);
                    close_all(s);
                    Some(act)
                }
                _ => None,
            }
        }
    }
}

/// Close everything — dropdown, popups, menu mode (the desktop UI Esc on the
/// top dropdown level / after activating an item).
fn close_all(s: &mut MenuNavState) {
    s.menu_kb = false;
    s.open_index = -1;
    s.sel_top = -1;
    s.sel_drop = -1;
    s.sel_mid = -1;
    s.sel_leaf = -1;
    s.sub1 = -1;
    s.sub2 = -1;
}

/// Collapse an open top-level dropdown back to the menu bar. When menu
/// mode was keyboard-initiated (`menu_kb`) the desktop UI keeps the title
/// highlighted and menu mode active; a MOUSE-opened dropdown
/// (`menu_kb == false` — click/hover opens never enter menu mode)
/// dismisses entirely instead of leaving phantom menu mode behind.
fn collapse_drop_to_title(s: &mut MenuNavState) {
    if s.menu_kb {
        s.sel_top = s.open_index;
        s.open_index = -1;
        s.sel_drop = -1;
        s.sel_mid = -1;
        s.sel_leaf = -1;
        s.sub1 = -1;
        s.sub2 = -1;
    } else {
        close_all(s);
    }
}

/// Close the innermost popup only (the desktop UI Esc inside a submenu).
fn close_innermost(s: &mut MenuNavState) {
    if s.sub2 >= 0 {
        s.sub2 = -1;
        s.sel_leaf = -1;
    } else if s.sub1 >= 0 {
        s.sub1 = -1;
        s.sel_mid = -1;
        s.sel_leaf = -1;
        s.sub2 = -1;
    } else {
        close_all(s);
    }
}

/// Left arrow: close the innermost popup, or at the top-level dropdown
/// move to the PREVIOUS top-level menu (the desktop UI `MenuStrip` dropdown
/// Left/Right traverse the menu bar — `ToolStripDropDown` delegates
/// unhandled Left/Right to the parent `MenuStrip`, which selects the
/// adjacent title and opens its dropdown). Only `Level::Drop` is a
/// top-level dropdown; `Sub1`/`Leaf` Left pops back to the parent
/// dropdown (`close_innermost`). Wraps around like `cycle_menu`.
fn left_key(s: &mut MenuNavState, ctx: &NavCtx, lvl: Level) {
    match lvl {
        Level::Title => {
            // the desktop UI MenuStrip: Left/Right on the menu bar move to the
            // adjacent title AND open its dropdown (arrow-only menu
            // traversal), like Down/Enter do for the highlighted title.
            let next = if s.sel_top < 0 {
                TITLES as i32 - 1
            } else {
                (s.sel_top - 1).rem_euclid(TITLES as i32)
            };
            open_dropdown(s, ctx, next);
        }
        Level::Drop => {
            // Top-level dropdown: Left moves to the previous menu title
            // and opens its dropdown (stock MenuStrip is right-handed —
            // `RightAlignedMenus` is unset — so Left = previous).
            cycle_menu(s, ctx, -1);
        }
        Level::Sub1 | Level::Leaf => close_innermost(s),
    }
}

/// Right arrow: open the highlighted row's popup; on a leaf row cycle
/// to the next top-level menu (the desktop UI behaviour). At the top-level
/// dropdown (`Level::Drop`) an unhandled Right likewise moves to the
/// NEXT top-level menu; inside submenus it pops/cycles the same way —
/// a submenu's Right on a leaf row still cycles the whole menu bar.
fn right_key(s: &mut MenuNavState, ctx: &NavCtx, lvl: Level) {
    match lvl {
        Level::Title => {
            // the desktop UI MenuStrip: Right on the menu bar moves to the
            // adjacent title AND opens its dropdown.
            let next = if s.sel_top < 0 {
                0
            } else {
                (s.sel_top + 1).rem_euclid(TITLES as i32)
            };
            open_dropdown(s, ctx, next);
        }
        Level::Drop => {
            let row = get(drop_rows_at(ctx, s.open_index), s.sel_drop);
            match row {
                Some(r) if r.selectable && r.popup => open_sub1(s, ctx),
                Some(r) if r.popup => {}
                _ => cycle_menu(s, ctx, 1),
            }
        }
        Level::Sub1 => {
            let row = get(ctx.mid, s.sel_mid);
            match row {
                Some(r) if r.selectable && r.popup => open_sub2(s, ctx),
                Some(r) if r.popup => {}
                _ => cycle_menu(s, ctx, 1),
            }
        }
        // Leaf rows have no popup — Right cycles to the next menu.
        Level::Leaf => cycle_menu(s, ctx, 1),
    }
}

/// Up/Down: move the level's highlight, skipping non-selectable rows.
fn vertical_key(s: &mut MenuNavState, ctx: &NavCtx, lvl: Level, dir: i32) {
    match lvl {
        Level::Title => {
            // Only Down opens the highlighted title's dropdown — there
            // is no row above the title strip, so Up is a no-op (the desktop UI
            // MenuStrip behavior).
            if dir > 0 {
                let idx = if s.sel_top >= 0 { s.sel_top } else { 0 };
                open_dropdown(s, ctx, idx);
            }
        }
        Level::Drop => {
            let rows = drop_rows_at(ctx, s.open_index);
            s.sel_drop = vertical_step(rows, s.sel_drop, dir);
            s.menu_kb = true;
        }
        Level::Sub1 => {
            s.sel_mid = vertical_step(ctx.mid, s.sel_mid, dir);
            s.menu_kb = true;
        }
        Level::Leaf => {
            s.sel_leaf = vertical_step(ctx.leaf, s.sel_leaf, dir);
            s.menu_kb = true;
        }
    }
}

/// Home/End: jump the level's highlight to its first/last selectable
/// row. On the title strip the "rows" are the TITLES menu titles
/// (always selectable); PageUp/PageDown are dropdown-only keys and do
/// nothing on the strip.
fn edge_key(s: &mut MenuNavState, ctx: &NavCtx, lvl: Level, first: bool) {
    match lvl {
        Level::Title => {
            s.sel_top = if first { 0 } else { TITLES as i32 - 1 };
            s.menu_kb = true;
        }
        Level::Drop => {
            let rows = drop_rows_at(ctx, s.open_index);
            s.sel_drop = edge_sel(rows, first);
            s.menu_kb = true;
        }
        Level::Sub1 => {
            s.sel_mid = edge_sel(ctx.mid, first);
            s.menu_kb = true;
        }
        Level::Leaf => {
            s.sel_leaf = edge_sel(ctx.leaf, first);
            s.menu_kb = true;
        }
    }
}

/// PageUp/PageDown: move the level's highlight a page of selectable
/// rows. No-op on the title strip (the desktop UI menu bar has no paging).
fn page_key(s: &mut MenuNavState, ctx: &NavCtx, lvl: Level, dir: i32) {
    match lvl {
        Level::Title => {}
        Level::Drop => {
            let rows = drop_rows_at(ctx, s.open_index);
            s.sel_drop = page_step(rows, s.sel_drop, dir);
            s.menu_kb = true;
        }
        Level::Sub1 => {
            s.sel_mid = page_step(ctx.mid, s.sel_mid, dir);
            s.menu_kb = true;
        }
        Level::Leaf => {
            s.sel_leaf = page_step(ctx.leaf, s.sel_leaf, dir);
            s.menu_kb = true;
        }
    }
}

/// Advance the menu navigation state machine by one key press.
///
pub fn nav_key(st: &MenuNavState, key: NavKey, ctx: &NavCtx) -> NavResult {
    let mut s = st.clone();
    sanitize(&mut s, ctx);
    let lvl = level(&s);
    let mut activate = None;

    match key {
        NavKey::Alt | NavKey::F10 => {
            // the desktop UI menuStrip1: Alt toggles menu mode. With a dropdown
            // open, Alt returns to the menu bar with that title
            // highlighted; a second Alt (or Esc) exits menu mode.
            if s.open_index >= 0 {
                s.sel_top = s.open_index;
                s.open_index = -1;
                s.sel_drop = -1;
                s.sel_mid = -1;
                s.sel_leaf = -1;
                s.sub1 = -1;
                s.sub2 = -1;
                s.menu_kb = true;
            } else if s.menu_kb {
                s.menu_kb = false;
                s.sel_top = -1;
            } else {
                s.menu_kb = true;
                s.sel_top = 0;
            }
        }
        NavKey::Esc => {
            if s.open_index >= 0 || s.menu_kb {
                match lvl {
                    // the desktop UI MenuStrip Esc pops ONE level: an open
                    // dropdown (no submenu) returns to the menu bar with
                    // its title still highlighted and menu mode kept —
                    // but only when menu mode was keyboard-initiated;
                    // a mouse-opened dropdown dismisses entirely.
                    // Only Esc on the title strip exits menu mode.
                    Level::Drop => collapse_drop_to_title(&mut s),
                    Level::Title => close_all(&mut s),
                    _ => close_innermost(&mut s),
                }
            }
        }
        NavKey::Enter | NavKey::Space => {
            // the desktop UI menus treat Space like Enter on the selected item.
            // A Space pressed during a live type-ahead search never
            // reaches here — the shell routes it into the buffer
            // (`extend_with_space`) — so this arm is exactly the
            // no-search activation.
            if s.open_index >= 0 || s.menu_kb {
                activate = enter_row(&mut s, ctx, lvl);
            }
        }
        NavKey::Home | NavKey::End => {
            if s.open_index >= 0 || s.menu_kb {
                edge_key(&mut s, ctx, lvl, key == NavKey::Home);
            }
        }
        NavKey::PageUp | NavKey::PageDown => {
            if s.open_index >= 0 || s.menu_kb {
                page_key(
                    &mut s,
                    ctx,
                    lvl,
                    if key == NavKey::PageDown { 1 } else { -1 },
                );
            }
        }
        NavKey::Up => {
            if s.open_index >= 0 || s.menu_kb {
                vertical_key(&mut s, ctx, lvl, -1);
            }
        }
        NavKey::Down => {
            if s.open_index >= 0 || s.menu_kb {
                vertical_key(&mut s, ctx, lvl, 1);
            }
        }
        NavKey::Left => {
            if s.open_index >= 0 || s.menu_kb {
                left_key(&mut s, ctx, lvl);
            }
        }
        NavKey::Right => {
            if s.open_index >= 0 || s.menu_kb {
                right_key(&mut s, ctx, lvl);
            }
        }
    }

    NavResult { state: s, activate }
}

/// A Unicode space separator (category Zs) other than the plain
/// Space: NBSP, ogham space mark, the U+2000..=U+200A spaces,
/// narrow NBSP, medium mathematical space and the ideographic
/// space. Labels can carry one verbatim (a Recent path whose file
/// name was saved with an NBSP renders as an ordinary blank), and
/// a keyboard/IME can deliver one where the user meant Space
/// (Shift+Space on typographic layouts, an IME commit) — visually
/// the same blank either way, so type-ahead folds every one to a
/// plain Space on BOTH sides (needle and label) instead of
/// letting it poison the prefix or hide the row. The zero-width
/// space and the line/paragraph separators are NOT in this set:
/// they are invisible/format chars and keep dropping with the
/// shared invisible set, and script-context blanks (braille
/// blank, Hangul fillers) keep their own spelling.
pub(crate) fn is_space_separator(c: char) -> bool {
    matches!(
        c,
        '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// Push `c` onto `out` in canonical decomposition (NFD): a
/// precomposed char expands to its base and combining marks, each
/// piece lowercased and decomposed again (a singleton decomposition
/// can land on an uppercase letter), so both sides of a type-ahead
/// comparison land on the same sequence however they were spelled.
/// Decomposition chains in the Unicode data are a few steps at
/// most; the depth bound only guards against a data cycle turning
/// into unbounded recursion.
fn push_decomposed(
    decomp: &icu_normalizer::properties::CanonicalDecompositionBorrowed<'_>,
    c: char,
    out: &mut Vec<char>,
    depth: u32,
) {
    use icu_normalizer::properties::Decomposed;
    if depth > 16 {
        out.push(c);
        return;
    }
    match decomp.decompose(c) {
        Decomposed::Default => out.push(c),
        Decomposed::Singleton(single) => {
            for lc in single.to_lowercase() {
                push_decomposed(decomp, lc, out, depth + 1);
            }
        }
        Decomposed::Expansion(first, second) => {
            for piece in [first, second] {
                for lc in piece.to_lowercase() {
                    push_decomposed(decomp, lc, out, depth + 1);
                }
            }
        }
    }
}

/// Lowercase `text`, fold every space separator to a plain Space
/// (see [`is_space_separator`]) and canonically decompose it
/// (NFD, with canonical mark ordering) — the comparison form for
/// type-ahead needles and labels on the menu, context-menu and
/// popup surfaces. Labels can carry user text (a Recent file name
/// above all), and the same visible name arrives decomposed from
/// one platform/IME and precomposed from another — macOS file
/// names and Vietnamese text with stacked marks are the everyday
/// cases — so matching verbatim made a row unreachable by the
/// spelling the user typed, and the reverse. Decomposition is
/// canonical only, mirroring Find: compatibility spellings stay
/// distinct (a ligature stays itself). Case folding keeps the
/// established full lowercase, so `İ` still expands to `i` plus
/// combining dot on both sides before decomposition ever sees it
/// and a plain `i` still prefixes it, unlike Find's simple fold.
pub(crate) fn fold_type_ahead_text(text: &str) -> String {
    let decomp = icu_normalizer::properties::CanonicalDecompositionBorrowed::new();
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    for c in text.chars() {
        if is_space_separator(c) {
            out.push(' ');
        } else {
            for lc in c.to_lowercase() {
                push_decomposed(&decomp, lc, &mut out, 0);
            }
        }
    }
    // Canonical ordering: stable-sort each maximal run of
    // combining marks (non-zero combining class) by class, so
    // marks typed in a non-canonical order (dot below after the
    // circumflex it canonically precedes) are the same word. A
    // starter (class 0) blocks reordering across it, exactly as
    // in NFD. `sort_by_key` is the stable sort.
    let ccc = icu_normalizer::properties::CanonicalCombiningClassMapBorrowed::new();
    let mut i = 0;
    while i < out.len() {
        if ccc.get_u8(out[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < out.len() && ccc.get_u8(out[i]) != 0 {
            i += 1;
        }
        out[start..i].sort_by_key(|&c| ccc.get_u8(c));
    }
    out.into_iter().collect()
}

/// Whether `needle` (as typed, before folding) is an extended
/// prefix — more than one typed unit — rather than a single
/// character that cycles. Judged on the typed spelling, since
/// lowering can expand a single char (`İ` -> `i` + combining dot)
/// without making it extended; a decomposed spelling of one
/// letter (base + combining marks, or a Hangul syllable spelled
/// as jamo) is likewise one unit, so it cycles exactly like its
/// precomposed spelling instead of staying on the current match.
/// A needle of combining marks alone keeps the plain char count:
/// there is no base for the marks to belong to.
pub fn type_ahead_is_extended(needle: &str) -> bool {
    fn is_lead(c: char) -> bool {
        matches!(c, '\u{1100}'..='\u{115e}' | '\u{a960}'..='\u{a97c}')
    }
    fn is_vowel(c: char) -> bool {
        matches!(c, '\u{1160}'..='\u{11a7}' | '\u{d7b0}'..='\u{d7c6}')
    }
    fn is_trail(c: char) -> bool {
        matches!(c, '\u{11a8}'..='\u{11ff}' | '\u{d7cb}'..='\u{d7fb}')
    }
    fn is_lv_syllable(c: char) -> bool {
        ('\u{ac00}'..='\u{d7a3}').contains(&c) && (c as u32 - 0xac00) % 28 == 0
    }
    let ccc = icu_normalizer::properties::CanonicalCombiningClassMapBorrowed::new();
    let mut units = 0usize;
    let mut chars = 0usize;
    let mut prev: Option<char> = None;
    for c in needle.chars() {
        chars += 1;
        if ccc.get_u8(c) != 0 {
            prev = Some(c);
            continue;
        }
        // A vowel jamo joins its lead and a trail jamo joins the
        // vowel (or a precomposed LV syllable): one syllable.
        let joins = prev.is_some_and(|p| {
            (is_lead(p) && is_vowel(c))
                || (is_vowel(p) && is_trail(c))
                || (is_lv_syllable(p) && is_trail(c))
        });
        if !joins {
            units += 1;
        }
        prev = Some(c);
    }
    if units == 0 {
        chars > 1
    } else {
        units > 1
    }
}

/// Index of the next selectable row whose `text` starts with `needle`
/// (already in [`fold_type_ahead_text`] form), searching AFTER `from`
/// and wrapping. When `extend` is set (the caller typed more than
/// one unit, see [`type_ahead_is_extended`]) the search stays on
/// `from` while it still matches; a single typed unit cycles.
/// -1 when none.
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

/// Menu/dropdown incremental search (the desktop UI `ToolStrip`/`MenuStrip`
/// type-ahead). `needle` is the caller's accumulated buffer; matching
/// is case-insensitive (lowered here, so callers need not pre-lower).
/// Only moves the highlight — a matched row with a popup does NOT
/// auto-open its submenu (same as arrow-key navigation, which requires
/// Right/Enter to descend).
pub fn type_ahead(st: &MenuNavState, needle: &str, ctx: &NavCtx) -> MenuNavState {
    let mut s = st.clone();
    if needle.is_empty() || !(s.open_index >= 0 || s.menu_kb) {
        return s;
    }
    sanitize(&mut s, ctx);
    let extend = type_ahead_is_extended(needle);
    let needle = &fold_type_ahead_text(needle);
    match level(&s) {
        Level::Title => {
            // Menu bar: pick the next title whose label starts with the
            // needle and open its dropdown (the desktop UI opens the menu).
            let n = TITLES_TEXT.len() as i32;
            // Same extend-prefix stay rule as `type_match`.
            if extend
                && s.sel_top >= 0
                && s.sel_top < n
                && fold_type_ahead_text(TITLES_TEXT[s.sel_top as usize])
                    .starts_with(needle.as_str())
            {
                let top = s.sel_top;
                open_dropdown(&mut s, ctx, top);
                return s;
            }
            for off in 1..=n {
                let i = (s.sel_top + off).rem_euclid(n);
                if fold_type_ahead_text(TITLES_TEXT[i as usize]).starts_with(needle.as_str()) {
                    open_dropdown(&mut s, ctx, i);
                    return s;
                }
            }
        }
        Level::Drop => {
            let rows = drop_rows_at(ctx, s.open_index);
            let hit = type_match(rows, needle, s.sel_drop, extend);
            if hit >= 0 {
                s.sel_drop = hit;
                s.sel_mid = -1;
                s.sel_leaf = -1;
                s.sub1 = -1;
                s.sub2 = -1;
            } else if !sel_valid(rows, s.sel_drop) {
                // No match keeps a valid highlight, but a stale one
                // (row removed/disabled under the open menu) clears.
                s.sel_drop = -1;
            }
        }
        Level::Sub1 => {
            let hit = type_match(ctx.mid, needle, s.sel_mid, extend);
            if hit >= 0 {
                s.sel_mid = hit;
                s.sel_leaf = -1;
                s.sub2 = -1;
            } else if !sel_valid(ctx.mid, s.sel_mid) {
                s.sel_mid = -1;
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
    // Typing is keyboard input — like the arrow/page keys it puts the
    // menu into keyboard mode even when the dropdown was mouse-opened.
    // Without this a mouse-opened dropdown + type-ahead + Esc took the
    // `menu_kb == false` `close_all` path (full dismiss) instead of
    // collapsing back to the highlighted title.
    s.menu_kb = true;
    s
}

// ---- Type-ahead buffer (shared by menu / context / popup) ------------

/// Whether one char of `*-nav-char` text can feed a type-ahead
/// buffer at all. Printable text in any script does
/// (accented/Vietnamese letters, IME-committed syllables,
/// combining marks); named keys arrive as PUA/control text and
/// must fall through. A plain Space or a space separator (NBSP
/// and friends, see [`is_space_separator`]) can feed it too —
/// labels contain blanks ("Save as...", a Recent path) and a
/// typed separator is the user spelling that blank — but only
/// mid-search, which [`TypeAheadBuffer::push`] enforces: a blank
/// with no live search falls through instead of starting a blank
/// prefix, so the standalone Space key keeps activating (the
/// shell offers it to [`TypeAheadBuffer::extend_with_space`]
/// first and only activates on `None`).
/// Other whitespace (tab, line/paragraph separators) still falls
/// through. The invisible set is filtered separately in
/// [`TypeAheadBuffer::push`], where the neighbouring chars are
/// known.
fn is_type_ahead_char(c: char) -> bool {
    !c.is_control()
        && (c == ' ' || is_space_separator(c) || !c.is_whitespace())
        && !matches!(
            c,
            '\u{e000}'..='\u{f8ff}'
                | '\u{f0000}'..='\u{ffffd}'
                | '\u{100000}'..='\u{10fffd}'
        )
}

/// Incremental-search buffer shared by the three type-ahead
/// surfaces (main menu strip, context menu, toolbar popups): the
/// typed prefix, when the last accepted keystroke landed, and
/// which dropdown it belongs to. The identity tuple is per
/// surface — menu (`menu-open-index`, `menu-sub1`, `menu-sub2`),
/// context (`context-nav-sub1`, `context-nav-sub2`), popup
/// (`open-menu`, `palette-open-index`, `palette-overflow-open`) —
/// so switching dropdowns starts a fresh search instead of
/// extending the previous dropdown's prefix.
///
/// Identity alone cannot tell a reopened dropdown from the same
/// dropdown still open: closing and reopening the same menu
/// restores the same tuple, so a prefix typed before the close
/// would silently extend after the reopen. The shell therefore
/// calls [`TypeAheadBuffer::reset`] on every open-state change
/// (the Slint `changed` handlers behind
/// `dropdown-open-state-changed`, pumped between input events);
/// sampling the open state on a timer tick is not enough,
/// because a close+reopen between two ticks leaves the sampled
/// state unchanged.
pub struct TypeAheadBuffer<I> {
    text: String,
    last: std::time::Instant,
    identity: Option<I>,
}

impl<I: PartialEq> TypeAheadBuffer<I> {
    pub fn new() -> Self {
        TypeAheadBuffer {
            text: String::new(),
            last: std::time::Instant::now(),
            identity: None,
        }
    }

    /// Drop the prefix and its dropdown identity: the next
    /// keystroke starts a fresh search even in the same dropdown
    /// inside the 1s window (nav keys, close, reopen).
    pub fn reset(&mut self) {
        self.text.clear();
        self.identity = None;
    }

    /// Offer the standalone Space key to the buffer before the
    /// shell treats it as activation. `Some(needle)` when a
    /// search is live (same dropdown identity, inside the 1s
    /// window, non-empty prefix): the blank extends the prefix
    /// so labels containing one ("Play from cursor", "Save
    /// as...") stay reachable by typing through them, and the
    /// caller must run type-ahead instead of activating — the
    /// same rule Shift+Space already followed by arriving as
    /// `*-nav-char` text. `None` when no search is live (empty,
    /// expired, or a different dropdown): the buffer is left
    /// untouched and the caller activates the highlighted row
    /// exactly as before. Alt/Option+Space never reaches here:
    /// the shell's modifier routing rejects Alt-held keys while
    /// a dropdown owns the keyboard (bare Alt already toggled
    /// menu mode, and Alt+Space is the window/system-menu chord
    /// on desktop platforms), and configured hotkey chords are
    /// matched before that gate — stealing it for type-ahead
    /// would break both.
    pub fn extend_with_space(&mut self, identity: I, now: std::time::Instant) -> Option<String> {
        self.push(" ", identity, now)
    }

    /// Feed one `*-nav-char` event; `Some(needle)` when the event
    /// carried type-ahead text (the key is consumed), `None` when it
    /// must fall through to other handlers.
    pub fn push(&mut self, text: &str, identity: I, now: std::time::Instant) -> Option<String> {
        // The buffer belongs to one dropdown: switching menus or
        // entering/leaving a submenu starts a fresh search at once,
        // not on the next shell tick. Within one dropdown the
        // prefix expires after a 1s pause.
        let fresh = self.identity.as_ref() != Some(&identity)
            || now.duration_since(self.last) > std::time::Duration::from_millis(1000);
        // Drop the shared invisible set (soft hyphen, bidi marks,
        // zero-width format chars, tag chars, Hangul fillers, the
        // braille blank, stray variation selectors, ...) the same
        // way the row labels render it — escaped or dropped there,
        // so a typed one could only poison the prefix: no label
        // contains it verbatim, and every later visible char would
        // extend a needle that can never match until the timeout.
        // Script-context spelling the labels keep verbatim stays
        // typeable: a variation selector after its base, a filler
        // or braille blank beside its script, a well-formed flag
        // tag sequence, and ZWNJ/ZWJ unconditionally (typed
        // between two letters, the following letter has not
        // arrived yet, so joining context cannot be judged here).
        // Neighbours are the live prefix plus this event's own
        // chars, mirroring the label rendering's original-text
        // neighbours.
        let prefix: Vec<char> = if fresh {
            Vec::new()
        } else {
            self.text.chars().collect()
        };
        let combined: Vec<char> = prefix.iter().copied().chain(text.chars()).collect();
        let keep_tag = openrecorder_engine::display_text::flag_tag_keep_mask(&combined);
        let chars: Vec<char> = combined[prefix.len()..]
            .iter()
            .enumerate()
            .filter(|(off, c)| {
                let i = prefix.len() + off;
                is_type_ahead_char(**c)
                    && (matches!(c, '\u{200c}' | '\u{200d}')
                        || keep_tag[i]
                        || !openrecorder_engine::display_text::escapes_in_context(
                            **c,
                            i.checked_sub(1).map(|j| combined[j]),
                            combined.get(i + 1).copied(),
                            true,
                        ))
            })
            // A space separator folds to a plain Space, matching
            // the label-side fold: the needle only ever carries
            // the one blank spelling.
            .map(|(_, c)| if is_space_separator(*c) { ' ' } else { *c })
            .collect();
        // Simulate on a copy first: a blank only extends a live
        // search (the command-list rule), so an event carrying
        // nothing but blanks with no live prefix — a lone NBSP, a
        // stray Space inside an IME commit — must fall through
        // without touching the buffer, its identity or its timer,
        // exactly like an invisible-only key. Blanks before the
        // first visible char of a multi-char event drop the same
        // way; blanks after it extend.
        let mut next = if fresh {
            String::new()
        } else {
            self.text.clone()
        };
        let mut accepted = false;
        for c in chars {
            if c == ' ' && next.is_empty() {
                continue;
            }
            accepted = true;
            // A repeated final char restarts the buffer so "sss"
            // cycles S-items. The comparison folds case per char
            // (é/É, s/S) but the needle keeps the typed case —
            // matching lowercases downstream, and pre-lowering a
            // char like İ would expand it to two code points and
            // break the single-char cycling rule there.
            if !next.is_empty() && next.chars().all(|b| b.to_lowercase().eq(c.to_lowercase())) {
                next.clear();
            }
            // Bound the prefix: past the longest plausible label
            // extra chars cannot narrow the match, and an
            // ever-growing needle would stay dead until the
            // timeout. Keeping the capped prefix preserves a
            // match already found.
            if next.chars().count() < 256 {
                next.push(c);
            }
        }
        if !accepted {
            return None;
        }
        self.text = next;
        self.identity = Some(identity);
        self.last = now;
        Some(self.text.clone())
    }
}

impl<I: PartialEq> Default for TypeAheadBuffer<I> {
    fn default() -> Self {
        Self::new()
    }
}

// ---- NavRow builders (generated Slint structs -> pure data) -----------

fn first_sel_idx(count: usize, selectable: impl Fn(usize) -> bool) -> i32 {
    (0..count)
        .find(|&i| selectable(i))
        .map(|i| i as i32)
        .unwrap_or(-1)
}

fn node1_selectable(n: &MenuNode1) -> bool {
    n.visible && !n.sep && n.enabled
}

fn node2_selectable(n: &MenuNode2) -> bool {
    n.visible && !n.sep && n.enabled
}

fn leaf_selectable(n: &MenuLeafItem) -> bool {
    n.visible && !n.sep && n.enabled
}

/// Rows of the File > Recent popup: `files[0..n)` then a separator at
/// `n` and "Clear recent items" at `n+1` (same indexing as
/// `MenuRecentPanel`).
pub fn recent_rows(files: &[String]) -> Vec<NavRow> {
    // `files` are display spellings; the action carries the
    // row index, resolved against the verbatim entry list at
    // dispatch (a non-UTF-8 entry has no string spelling to
    // carry).
    let mut rows: Vec<NavRow> = files
        .iter()
        .enumerate()
        .map(|(i, f)| NavRow {
            selectable: true,
            popup: false,
            sub_first: -1,
            action: format!("file.open-recent-index:{i}"),
            kind: 0,
            // Display/type-ahead text is the bounded escaped
            // label the panel shows.
            text: crate::dialog_text::bounded_title_path_line(f),
        })
        .collect();
    rows.push(NavRow {
        selectable: false,
        popup: false,
        sub_first: -1,
        action: String::new(),
        kind: 0,
        text: String::new(),
    });
    rows.push(NavRow {
        selectable: true,
        popup: false,
        sub_first: -1,
        action: "file.clear-recent".to_string(),
        kind: 0,
        text: "Clear recent items".to_string(),
    });
    rows
}

/// Drop-level (`MenuNode1`) rows for one top-level menu.
pub fn drop_rows(items: &ModelRc<MenuNode1>, recent: &[String]) -> Vec<NavRow> {
    let recent_rows = recent_rows(recent);
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|n| {
            let sub_first = if n.recent {
                first_sel(&recent_rows)
            } else if n.children.row_count() > 0 {
                first_sel_idx(n.children.row_count(), |i| {
                    n.children
                        .row_data(i)
                        .map(|c| node2_selectable(&c))
                        .unwrap_or(false)
                })
            } else {
                -1
            };
            NavRow {
                selectable: node1_selectable(&n),
                popup: n.recent || n.children.row_count() > 0,
                sub_first,
                action: n.action.to_string(),
                kind: n.kind,
                text: n.label.to_string(),
            }
        })
        .collect()
}

/// Mid-level (`MenuNode2`) rows — children of an open drop row.
pub fn mid_rows(items: &ModelRc<MenuNode2>) -> Vec<NavRow> {
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|n| {
            let sub_first = if n.children.row_count() > 0 {
                first_sel_idx(n.children.row_count(), |i| {
                    n.children
                        .row_data(i)
                        .map(|c| leaf_selectable(&c))
                        .unwrap_or(false)
                })
            } else {
                -1
            };
            NavRow {
                selectable: node2_selectable(&n),
                popup: n.children.row_count() > 0,
                sub_first,
                action: n.action.to_string(),
                kind: n.kind,
                text: n.label.to_string(),
            }
        })
        .collect()
}

/// Leaf-level (`MenuLeafItem`) rows — grandchildren of a mid row.
pub fn leaf_rows(items: &ModelRc<MenuLeafItem>) -> Vec<NavRow> {
    (0..items.row_count())
        .filter_map(|i| items.row_data(i))
        .map(|n| NavRow {
            selectable: leaf_selectable(&n),
            popup: false,
            sub_first: -1,
            action: n.action.to_string(),
            kind: n.kind,
            text: n.label.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The `menu-kb` reset on a body click lives Slint-side — the
    // `main_window.slint` body click-catcher clears `menu-kb` /
    // `menu-sel-*` / `menu-sub*` directly without a Rust callback — so
    // that transition is not headless-testable here (the shell tick in
    // `main.rs` watches the resulting property edges instead).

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

    /// File-menu-shaped drop level: leaf, leaf, sep, popup, leaf.
    fn drop() -> Vec<NavRow> {
        vec![
            row(true, false, -1, "a"),
            row(true, false, -1, "b"),
            row(false, false, -1, ""), // separator
            row(true, true, 0, ""),    // submenu -> mid level
            row(true, false, -1, "c"),
        ]
    }

    fn mid() -> Vec<NavRow> {
        vec![
            row(true, false, -1, "m1"),
            row(false, false, -1, ""), // separator
            row(true, true, 1, ""),    // leaf popup -> leaf level
        ]
    }

    fn leaf() -> Vec<NavRow> {
        vec![
            row(true, false, -1, "l0"),
            row(false, false, -1, ""),
            row(true, false, -1, "l2"),
        ]
    }

    fn ctx<'a>(menus: &'a [Vec<NavRow>], mid: &'a [NavRow], leaf: &'a [NavRow]) -> NavCtx<'a> {
        NavCtx { menus, mid, leaf }
    }

    fn seven_menus() -> Vec<Vec<NavRow>> {
        let mut v = vec![drop()];
        v.resize(TITLES, drop());
        v
    }

    #[test]
    fn alt_enters_menu_mode_on_first_title() {
        let st = MenuNavState::default();
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Alt, &ctx(&menus, &m, &l));
        assert!(res.state.menu_kb);
        assert_eq!(res.state.sel_top, 0);
        assert_eq!(res.state.open_index, -1);
    }

    #[test]
    fn second_alt_exits_menu_mode() {
        let st = MenuNavState {
            menu_kb: true,
            sel_top: 2,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Alt, &ctx(&menus, &m, &l));
        assert!(!res.state.menu_kb);
        assert_eq!(res.state.sel_top, -1);
    }

    #[test]
    fn title_left_right_opens_adjacent_dropdown() {
        // the desktop UI MenuStrip: Left/Right on the menu bar move to the
        // adjacent title AND open its dropdown (arrow-only traversal).
        let st = MenuNavState {
            menu_kb: true,
            sel_top: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        // Left wraps to the last title and opens its dropdown.
        let res = nav_key(&st, NavKey::Left, &c);
        assert_eq!(res.state.sel_top, TITLES as i32 - 1);
        assert_eq!(res.state.open_index, TITLES as i32 - 1);
        assert_eq!(res.state.sel_drop, 0);
        assert!(res.state.menu_kb);
        // Right from the open dropdown's title level is not reachable
        // here (level is Drop now); restart at title level for Right.
        let st_top = MenuNavState {
            menu_kb: true,
            sel_top: 0,
            ..Default::default()
        };
        let res = nav_key(&st_top, NavKey::Right, &c);
        assert_eq!(res.state.sel_top, 1);
        assert_eq!(res.state.open_index, 1);
        assert_eq!(res.state.sel_drop, 0);
        // Right wraps past Help back to File.
        let st_help = MenuNavState {
            menu_kb: true,
            sel_top: TITLES as i32 - 1,
            ..Default::default()
        };
        let res = nav_key(&st_help, NavKey::Right, &c);
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_top, 0);
    }

    #[test]
    fn down_opens_dropdown_with_first_selectable() {
        let st = MenuNavState {
            menu_kb: true,
            sel_top: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Down, &ctx(&menus, &m, &l));
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_drop, 0);
        assert_eq!(res.state.sel_top, 0);
    }

    #[test]
    fn vertical_skips_separator_and_stops_at_ends() {
        // drop(): selectable at 0,1 then sep at 2 -> Down from 1 lands on 3.
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 1,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_drop, 3);
        // Down again -> 4; again -> stays 4 (no wrap).
        let res = nav_key(&res.state, NavKey::Down, &c);
        assert_eq!(res.state.sel_drop, 4);
        let res = nav_key(&res.state, NavKey::Down, &c);
        assert_eq!(res.state.sel_drop, 4);
        // Up from 4 crosses the separator back to 3, then 1.
        let res = nav_key(&res.state, NavKey::Up, &c);
        assert_eq!(res.state.sel_drop, 3);
        let res = nav_key(&res.state, NavKey::Up, &c);
        assert_eq!(res.state.sel_drop, 1);
    }

    #[test]
    fn up_from_no_selection_lands_on_last_row() {
        // the desktop UI ToolStripDropDown: Up with no highlight selects the
        // LAST selectable row (same rule popup_nav/context_nav follow).
        let st = MenuNavState {
            open_index: 0,
            sel_drop: -1,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Up, &ctx(&menus, &m, &l));
        assert_eq!(res.state.sel_drop, 4); // last selectable in drop()
                                           // Down from -1 still selects the first selectable row.
        let res = nav_key(&st, NavKey::Down, &ctx(&menus, &m, &l));
        assert_eq!(res.state.sel_drop, 0);
    }

    #[test]
    fn home_end_jump_to_level_edges() {
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 2,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        // Home -> first selectable (0), End -> last selectable (4).
        let res = nav_key(&st, NavKey::Home, &c);
        assert_eq!(res.state.sel_drop, 0);
        let res = nav_key(&st, NavKey::End, &c);
        assert_eq!(res.state.sel_drop, 4);
        // Title level: Home/End move across the 7 menu titles.
        let st_top = MenuNavState {
            menu_kb: true,
            sel_top: 3,
            ..Default::default()
        };
        let res = nav_key(&st_top, NavKey::Home, &c);
        assert_eq!(res.state.sel_top, 0);
        let res = nav_key(&st_top, NavKey::End, &c);
        assert_eq!(res.state.sel_top, TITLES as i32 - 1);
    }

    #[test]
    fn page_keys_move_a_page_of_selectable_rows() {
        // drop() selectable rows: 0,1,3,4 — fewer than PAGE_ROWS, so a
        // page lands on the level's end.
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let res = nav_key(&st, NavKey::PageDown, &c);
        assert_eq!(res.state.sel_drop, 4);
        let res = nav_key(&st, NavKey::PageUp, &c);
        assert_eq!(res.state.sel_drop, 0);
        // From -1 PageDown lands on the first selectable row.
        let st_none = MenuNavState {
            open_index: 0,
            sel_drop: -1,
            ..Default::default()
        };
        let res = nav_key(&st_none, NavKey::PageDown, &c);
        assert_eq!(res.state.sel_drop, 0);
    }

    #[test]
    fn space_activates_like_enter() {
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let res = nav_key(&st, NavKey::Space, &c);
        assert_eq!(res.activate, Some(("a".to_string(), 0)));
        assert_eq!(res.state.open_index, -1);
    }

    #[test]
    fn right_opens_submenu_and_enter_descends() {
        // sel_drop=3 is the popup row (sub_first=0).
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            ..Default::default()
        };
        let menus = seven_menus();
        let mv = mid();
        let lv = leaf();
        let res = nav_key(&st, NavKey::Right, &ctx(&menus, &mv, &lv));
        assert_eq!(res.state.sub1, 3);
        assert_eq!(res.state.sel_mid, 0);
        assert_eq!(res.state.sub2, -1);
        // Enter on mid row 2 (popup, sub_first=1) opens leaf level.
        let st2 = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 2,
            ..Default::default()
        };
        let res = nav_key(&st2, NavKey::Enter, &ctx(&menus, &mv, &lv));
        assert_eq!(res.state.sub2, 2);
        assert_eq!(res.state.sel_leaf, 1);
        assert!(res.activate.is_none());
    }

    #[test]
    fn enter_on_leaf_activates_and_closes_all() {
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 0,
            sub2: 2,
            sel_leaf: 2,
            ..Default::default()
        };
        let menus = seven_menus();
        let mv = mid();
        let lv = leaf();
        let res = nav_key(&st, NavKey::Enter, &ctx(&menus, &mv, &lv));
        assert_eq!(res.activate, Some(("l2".to_string(), 0)));
        assert_eq!(res.state.open_index, -1);
        assert!(!res.state.menu_kb);
        assert_eq!(res.state.sel_leaf, -1);
    }

    #[test]
    fn esc_closes_innermost_first() {
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 2,
            sub2: 2,
            sel_leaf: 1,
            ..Default::default()
        };
        let menus = seven_menus();
        let mv = mid();
        let lv = leaf();
        let c = ctx(&menus, &mv, &lv);
        // Esc at leaf level closes only sub2.
        let res = nav_key(&st, NavKey::Esc, &c);
        assert_eq!(res.state.sub2, -1);
        assert_eq!(res.state.sel_leaf, -1);
        assert_eq!(res.state.sub1, 3);
        assert_eq!(res.state.open_index, 0);
        // Esc at sub1 level closes sub1 -> back to drop level.
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_mid, -1);
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_drop, 3);
        // Esc at drop level returns to the menu bar: dropdown closed,
        // title highlighted, menu mode kept (the desktop UI pops one level).
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert_eq!(res.state.open_index, -1);
        assert_eq!(res.state.sel_top, 0);
        assert!(res.state.menu_kb);
        // A second Esc on the title strip exits menu mode entirely.
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert!(!res.state.menu_kb);
        assert_eq!(res.state.sel_top, -1);
    }

    #[test]
    fn esc_at_drop_returns_to_title_then_exits() {
        let st = MenuNavState {
            menu_kb: true,
            open_index: 2,
            sel_drop: 1,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        // First Esc: dropdown -> menu bar, title 2 stays highlighted.
        let res = nav_key(&st, NavKey::Esc, &c);
        assert_eq!(res.state.open_index, -1);
        assert_eq!(res.state.sel_top, 2);
        assert_eq!(res.state.sel_drop, -1);
        assert!(res.state.menu_kb);
        // Second Esc: title level -> menu mode off.
        let res = nav_key(&res.state, NavKey::Esc, &c);
        assert!(!res.state.menu_kb);
        assert_eq!(res.state.sel_top, -1);
    }

    #[test]
    fn left_at_top_dropdown_cycles_to_previous_menu() {
        // the desktop UI MenuStrip: Left inside a TOP-LEVEL dropdown moves to
        // the previous menu title and opens its dropdown (arrow-only
        // menu-bar traversal) — it does NOT collapse to the title.
        let st = MenuNavState {
            menu_kb: true,
            open_index: 2,
            sel_drop: 1,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Left, &ctx(&menus, &m, &l));
        assert_eq!(res.state.open_index, 1);
        assert_eq!(res.state.sel_top, 1);
        assert_eq!(res.state.sel_drop, 0);
        assert!(res.state.menu_kb);
        // Left wraps: File's dropdown Left -> Help's dropdown.
        let st_file = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        let res = nav_key(&st_file, NavKey::Left, &ctx(&menus, &m, &l));
        assert_eq!(res.state.open_index, TITLES as i32 - 1);
        assert_eq!(res.state.sel_top, TITLES as i32 - 1);
        // A mouse-opened dropdown (menu_kb == false) traverses the same
        // way — the arrow key itself puts the menu into keyboard mode.
        let st_mouse = MenuNavState {
            open_index: 3,
            sel_drop: 0,
            ..Default::default()
        };
        let res = nav_key(&st_mouse, NavKey::Left, &ctx(&menus, &m, &l));
        assert_eq!(res.state.open_index, 2);
        assert!(res.state.menu_kb);
    }

    #[test]
    fn left_inside_submenus_still_pops_innermost() {
        // Only the TOP-LEVEL dropdown traverses the menu bar on Left;
        // submenu levels close the innermost popup back to the parent.
        let menus = seven_menus();
        let mv = mid();
        let lv = leaf();
        let c = ctx(&menus, &mv, &lv);
        // Drop -> sub1 open; Left at Sub1 closes sub1 only.
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 0,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Left, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_mid, -1);
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_drop, 3);
        // Leaf level: Left closes sub2, keeping sub1 open.
        let st2 = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 2,
            sub2: 2,
            sel_leaf: 0,
            ..Default::default()
        };
        let res = nav_key(&st2, NavKey::Left, &c);
        assert_eq!(res.state.sub2, -1);
        assert_eq!(res.state.sel_leaf, -1);
        assert_eq!(res.state.sub1, 3);
        assert_eq!(res.state.open_index, 0);
    }

    #[test]
    fn right_at_top_dropdown_leaf_row_cycles_to_next_menu() {
        // the desktop UI: Right on a leaf row of the top-level dropdown moves
        // to the NEXT menu title and opens its dropdown.
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 0, // leaf row "a"
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Right, &ctx(&menus, &m, &l));
        assert_eq!(res.state.open_index, 1);
        assert_eq!(res.state.sel_top, 1);
        assert_eq!(res.state.sel_drop, 0);
        assert!(res.state.menu_kb);
        // Right wraps past Help back to File.
        let st_help = MenuNavState {
            menu_kb: true,
            open_index: TITLES as i32 - 1,
            sel_drop: 4,
            ..Default::default()
        };
        let res = nav_key(&st_help, NavKey::Right, &ctx(&menus, &m, &l));
        assert_eq!(res.state.open_index, 0);
    }

    #[test]
    fn disabled_popup_row_never_opens_submenu() {
        // the desktop UI: a disabled ToolStripMenuItem (enabled=false) does
        // not expand on Enter/Right even when it carries children.
        let mut menus = seven_menus();
        menus[0] = vec![
            row(true, false, -1, "a"),
            row(false, true, 0, ""), // disabled "Recent"-style popup row
            row(true, false, -1, "c"),
        ];
        let mv = mid();
        let lv = leaf();
        let c = ctx(&menus, &mv, &lv);
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 1,
            ..Default::default()
        };
        // Enter: no activation, no submenu.
        let res = nav_key(&st, NavKey::Enter, &c);
        assert!(res.activate.is_none());
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.open_index, 0);
        // Right: still no submenu (popup arm swallows it — disabled
        // rows can never be highlighted by the vertical scan anyway).
        let res = nav_key(&st, NavKey::Right, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.open_index, 0);
        // Same guard one level down: disabled mid popup row.
        let st2 = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 1, // mid()[1] is a separator (selectable=false)
            ..Default::default()
        };
        let res = nav_key(&st2, NavKey::Enter, &c);
        assert_eq!(res.state.sub2, -1);
        let res = nav_key(&st2, NavKey::Right, &c);
        assert_eq!(res.state.sub2, -1);
    }

    #[test]
    fn right_on_leaf_cycles_to_next_menu() {
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 0,
            sub2: 2,
            sel_leaf: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let mv = mid();
        let lv = leaf();
        let res = nav_key(&st, NavKey::Right, &ctx(&menus, &mv, &lv));
        assert_eq!(res.state.open_index, 1);
        assert_eq!(res.state.sel_drop, 0);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sub2, -1);
    }

    #[test]
    fn stale_selection_recovers_when_row_set_shrinks() {
        // File > Recent rebuilds can shrink the open dropdown's rows
        // under a stale `sel_drop` — `step` clamps an out-of-range
        // `from` to -1 so Down lands on the first selectable row
        // instead of pinning the highlight forever.
        let mut menus = seven_menus();
        menus[0] = vec![row(true, false, -1, "a"), row(true, false, -1, "b")];
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 4, // stale: menus[0] now has only 2 rows
            ..Default::default()
        };
        // Down from the stale index -> first selectable row.
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_drop, 0);
        // Up from the stale index -> last selectable row.
        let res = nav_key(&st, NavKey::Up, &c);
        assert_eq!(res.state.sel_drop, 1);
        // Enter on the still-stale index: `get` returns None, so no
        // activation and the state is kept — no panic, no phantom fire.
        let res = nav_key(&st, NavKey::Enter, &c);
        assert!(res.activate.is_none());
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_drop, 4);
        // Once re-highlighted by an arrow key, Enter activates normally.
        let st_fixed = MenuNavState {
            open_index: 0,
            sel_drop: 1,
            ..Default::default()
        };
        let res = nav_key(&st_fixed, NavKey::Enter, &c);
        assert_eq!(res.activate, Some(("b".to_string(), 0)));
    }

    #[test]
    fn stale_sub_selection_recovers_when_popup_shrinks() {
        // Same clamp on the sub1 level: `sel_mid` out of range after the
        // mid popup shrank must re-land on a selectable row.
        let menus = seven_menus();
        let mv = vec![row(true, false, -1, "m0")];
        let lv = vec![];
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 2, // stale: mid() shrank to a single row
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Down, &ctx(&menus, &mv, &lv));
        assert_eq!(res.state.sel_mid, 0);
        let res = nav_key(&st, NavKey::Up, &ctx(&menus, &mv, &lv));
        assert_eq!(res.state.sel_mid, 0);
    }

    #[test]
    fn enter_on_separator_does_nothing() {
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 2,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Enter, &ctx(&menus, &m, &l));
        assert!(res.activate.is_none());
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_drop, 2);
    }

    #[test]
    fn enter_on_drop_leaf_activates() {
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let res = nav_key(&st, NavKey::Enter, &ctx(&menus, &m, &l));
        assert_eq!(res.activate, Some(("a".to_string(), 0)));
        assert_eq!(res.state.open_index, -1);
    }

    #[test]
    fn recent_rows_indexing() {
        let files = vec!["a.mcr".to_string(), "b.mcr".to_string()];
        let rows = recent_rows(&files);
        assert_eq!(rows.len(), 4);
        assert!(rows[0].selectable && rows[0].action == "file.open-recent-index:0");
        assert!(rows[1].selectable);
        assert!(!rows[2].selectable); // separator
        assert!(rows[3].selectable && rows[3].action == "file.clear-recent");
        // A stored path with a newline/bidi/zero-width char shows
        // as one bounded escaped label; the action carries only
        // the row index.
        let evil = vec!["/tmp/evil\n\u{202e}\u{200b}x.mcr".to_string()];
        let rows = recent_rows(&evil);
        assert_eq!(rows[0].text, "/tmp/evil\\n\\u{202e}\\u{200b}x.mcr");
        assert_eq!(rows[0].action, "file.open-recent-index:0");
    }

    /// drop() with labels so type-ahead has something to match.
    fn labeled_drop() -> Vec<NavRow> {
        vec![
            NavRow {
                text: "Open".into(),
                ..row(true, false, -1, "a")
            },
            NavRow {
                text: "Save".into(),
                ..row(true, false, -1, "b")
            },
            row(false, false, -1, ""),
            NavRow {
                text: "Recent".into(),
                ..row(true, true, 0, "")
            },
            NavRow {
                text: "Exit".into(),
                ..row(true, false, -1, "c")
            },
        ]
    }

    #[test]
    fn type_ahead_on_titles_opens_matching_menu() {
        let st = MenuNavState {
            menu_kb: true,
            sel_top: 0,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        // "h" -> Help is index 6; search wraps past File..Tools.
        let ns = type_ahead(&st, "h", &ctx(&menus, &m, &l));
        assert_eq!(ns.open_index, 6);
        assert!(ns.menu_kb);
    }

    #[test]
    fn type_ahead_on_drop_moves_highlight_and_skips_separators() {
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        let mut menus = seven_menus();
        menus[0] = labeled_drop();
        let m = vec![];
        let l = vec![];
        let ns = type_ahead(&st, "e", &ctx(&menus, &m, &l));
        // "e" matches "Exit" at index 4 (searched after sel_drop=0).
        assert_eq!(ns.sel_drop, 4);
        // Multi-char needle narrows further.
        let ns = type_ahead(&ns, "ex", &ctx(&menus, &m, &l));
        assert_eq!(ns.sel_drop, 4);
    }

    #[test]
    fn type_ahead_extending_prefix_stays_on_match() {
        // Typing "s" then "a" ("sa") must stay on the row the first
        // keystroke landed on while it still matches — searching after
        // it on every keystroke ping-pongs between same-prefix rows
        // (Save / Save as...) and never settles, the same bug the
        // command list's type-ahead already guards against. A fresh
        // single-char needle still cycles to the next match.
        let st = MenuNavState {
            open_index: 0,
            sel_drop: -1,
            ..Default::default()
        };
        let mut menus = seven_menus();
        menus[0] = vec![
            NavRow {
                text: "Save".into(),
                ..row(true, false, -1, "a")
            },
            NavRow {
                text: "Save as...".into(),
                ..row(true, false, -1, "b")
            },
            NavRow {
                text: "Select all".into(),
                ..row(true, false, -1, "c")
            },
        ];
        let m = vec![];
        let l = vec![];
        let ns = type_ahead(&st, "s", &ctx(&menus, &m, &l));
        assert_eq!(ns.sel_drop, 0);
        let ns = type_ahead(&ns, "sa", &ctx(&menus, &m, &l));
        assert_eq!(ns.sel_drop, 0);
        let ns = type_ahead(&ns, "sav", &ctx(&menus, &m, &l));
        assert_eq!(ns.sel_drop, 0);
        // Single-char restart still cycles.
        let ns = type_ahead(&ns, "s", &ctx(&menus, &m, &l));
        assert_eq!(ns.sel_drop, 1);
    }

    #[test]
    fn type_ahead_no_match_keeps_selection_but_marks_kb() {
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 1,
            ..Default::default()
        };
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let ns = type_ahead(&st, "zzz", &ctx(&menus, &m, &l));
        // No row matches: the selection is untouched, but the
        // keystroke is still keyboard input — `menu_kb` flips like an
        // arrow press so a following Esc collapses to the title
        // instead of dismissing a mouse-opened dropdown outright.
        assert_eq!(ns.sel_drop, st.sel_drop);
        assert_eq!(ns.open_index, st.open_index);
        assert!(ns.menu_kb);
    }

    #[test]
    fn type_ahead_inactive_without_menu() {
        let st = MenuNavState::default();
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let ns = type_ahead(&st, "f", &ctx(&menus, &m, &l));
        assert_eq!(ns, st);
    }

    #[test]
    fn page_keys_recover_from_stale_selection_and_clamp() {
        // 15 selectable rows: a page is PAGE_ROWS steps, clamped at the
        // ends (no wrap). A stale selection past the shrunken row set
        // must recover like `step` does — PageDown lands on the FIRST
        // selectable row, PageUp on the LAST — instead of counting the
        // recovery landing as page step 1 and paging on from there.
        let mut menus = seven_menus();
        menus[0] = (0..15)
            .map(|i| row(true, false, -1, &format!("a{i}")))
            .collect();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 99, // stale: only 15 rows now
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::PageDown, &c);
        assert_eq!(res.state.sel_drop, 0);
        let res = nav_key(&st, NavKey::PageUp, &c);
        assert_eq!(res.state.sel_drop, 14);
        // Normal paging: 10 steps down, clamp at the last row, back up.
        let st0 = MenuNavState {
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        let res = nav_key(&st0, NavKey::PageDown, &c);
        assert_eq!(res.state.sel_drop, 10);
        let res = nav_key(&res.state, NavKey::PageDown, &c);
        assert_eq!(res.state.sel_drop, 14);
        let res = nav_key(&res.state, NavKey::PageDown, &c);
        assert_eq!(res.state.sel_drop, 14);
        let res = nav_key(&res.state, NavKey::PageUp, &c);
        assert_eq!(res.state.sel_drop, 4);
        let res = nav_key(&res.state, NavKey::PageUp, &c);
        assert_eq!(res.state.sel_drop, 0);
    }

    #[test]
    fn empty_single_and_all_disabled_levels_clear_stale_selection() {
        let m = vec![];
        let l = vec![];
        // All-disabled level with a stale highlight on a disabled row:
        // arrows/Home/End/Page must clear it to "none" instead of
        // pinning the highlight on a row Enter can never activate;
        // the next Down then starts from the first selectable row
        // once one exists again.
        let mut menus = seven_menus();
        menus[0] = vec![
            row(false, false, -1, ""),
            row(false, false, -1, "x"),
            row(false, false, -1, ""),
        ];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 1,
            ..Default::default()
        };
        for key in [
            NavKey::Down,
            NavKey::Up,
            NavKey::Home,
            NavKey::End,
            NavKey::PageDown,
            NavKey::PageUp,
        ] {
            let res = nav_key(&st, key, &c);
            assert_eq!(res.state.sel_drop, -1, "{key:?} must clear stale sel");
            assert!(res.activate.is_none());
        }
        // Empty level: stale selection clears the same way, Enter and
        // type-ahead stay inert, Esc still collapses to the title.
        menus[0] = vec![];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 3,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sel_drop, -1);
        let res = nav_key(&st, NavKey::Enter, &c);
        assert!(res.activate.is_none());
        let ns = type_ahead(&st, "a", &c);
        assert_eq!(ns.sel_drop, -1);
        let res = nav_key(&st, NavKey::Esc, &c);
        assert_eq!(res.state.open_index, -1);
        assert_eq!(res.state.sel_top, 0);
        // Single selectable row: every vertical/page/edge key stays on
        // it, and Enter fires its exact action and kind.
        menus[0] = vec![NavRow {
            kind: 1,
            ..row(true, false, -1, "only")
        }];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };
        for key in [
            NavKey::Down,
            NavKey::Up,
            NavKey::Home,
            NavKey::End,
            NavKey::PageDown,
            NavKey::PageUp,
        ] {
            let res = nav_key(&st, key, &c);
            assert_eq!(res.state.sel_drop, 0, "{key:?} must stay on the row");
        }
        let res = nav_key(&st, NavKey::Enter, &c);
        assert_eq!(res.activate, Some(("only".to_string(), 1)));
    }

    #[test]
    fn stale_title_and_open_index_never_activate_invisible_menu() {
        // `sel_top`/`open_index` past the last title name no rendered
        // menu: acting on the clamped row set would fire an item from
        // a dropdown nobody can see. The state must first recover to
        // a real title/dropdown (and never overflow on extreme values).
        let menus = seven_menus();
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        // Enter on a stale title opens the first dropdown instead of
        // opening (and later activating from) a phantom index.
        let st = MenuNavState {
            menu_kb: true,
            sel_top: 99,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Enter, &c);
        assert_eq!(res.state.open_index, 0);
        assert_eq!(res.state.sel_top, 0);
        assert!(res.activate.is_none());
        // Right from an extreme stale title: no overflow, recovers to
        // the no-selection rule (first title).
        let st = MenuNavState {
            menu_kb: true,
            sel_top: i32::MAX,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Right, &c);
        assert_eq!(res.state.open_index, 0);
        // Enter with a stale open index must not fire the clamped
        // menu's highlighted row; it recovers to the title level and
        // opens that title's dropdown.
        let st = MenuNavState {
            menu_kb: true,
            open_index: 99,
            sel_top: 2,
            sel_drop: 0,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Enter, &c);
        assert!(res.activate.is_none());
        assert_eq!(res.state.open_index, 2);
        assert_eq!(res.state.sel_drop, 0);
        // Down with a stale open index likewise opens a real dropdown
        // instead of moving a highlight inside an invisible one.
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.open_index, 2);
        assert_eq!(res.state.sel_drop, 0);
    }

    #[test]
    fn stale_submenu_indices_collapse_to_parent_level() {
        // sub1/sub2 past the parent row set (or pointing at a row that
        // no longer opens a popup) describe a popup that is not on
        // screen: keys must act on the parent level again instead of
        // stepping an empty row set or cycling the whole menu bar.
        let menus = seven_menus();
        let mv = mid();
        let lv = leaf();
        let c = ctx(&menus, &mv, &lv);
        // sub1 stale: Down moves the drop highlight (1 -> 3, skipping
        // the separator), it does not step the phantom mid level.
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 1,
            sub1: 99,
            sel_mid: 0,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_drop, 3);
        // sub1 pointing at a leaf row: same collapse.
        let st = MenuNavState {
            sub1: 0, // drop()[0] is a leaf, not a popup
            ..st
        };
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sub1, -1);
        assert_eq!(res.state.sel_drop, 3);
        // sub2 stale: Down moves the mid highlight, sub1 stays open.
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: 0,
            sub2: 99,
            sel_leaf: 0,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Down, &c);
        assert_eq!(res.state.sub2, -1);
        assert_eq!(res.state.sub1, 3);
        assert_eq!(res.state.sel_mid, 2); // skips the separator at 1
    }

    #[test]
    fn popup_with_no_selectable_child_opens_and_escapes() {
        // A popup whose children are all disabled/invisible has
        // sub_first == -1, but the row itself is selectable: Right /
        // Enter / Space must still open it (mouse hover does), with
        // no highlight inside, and Esc/Left must pop back out — the
        // keyboard user is not silently refused the submenu.
        let mut menus = seven_menus();
        menus[0] = vec![
            row(true, false, -1, "a"),
            row(true, true, -1, ""), // popup, no selectable child
        ];
        // Children of the drop popup: nothing selectable at all.
        let mv = vec![row(false, false, -1, "x"), row(false, true, -1, "")];
        let lv = vec![row(false, false, -1, "y")];
        let c = ctx(&menus, &mv, &lv);
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 1,
            ..Default::default()
        };
        let res = nav_key(&st, NavKey::Right, &c);
        assert_eq!(res.state.sub1, 1);
        assert_eq!(res.state.sel_mid, -1);
        // Down inside the all-disabled popup keeps "none"; Enter is
        // inert; Esc pops back to the drop level.
        let res2 = nav_key(&res.state, NavKey::Down, &c);
        assert_eq!(res2.state.sel_mid, -1);
        assert_eq!(res2.state.sub1, 1);
        let res2 = nav_key(&res.state, NavKey::Enter, &c);
        assert!(res2.activate.is_none());
        assert_eq!(res2.state.sub1, 1);
        let res2 = nav_key(&res.state, NavKey::Esc, &c);
        assert_eq!(res2.state.sub1, -1);
        assert_eq!(res2.state.open_index, 0);
        // Space descends like Enter, one level further down too
        // (here the mid level's nested popup row is selectable, its
        // own children are not).
        let res = nav_key(&st, NavKey::Space, &c);
        assert_eq!(res.state.sub1, 1);
        let mv = vec![
            row(false, false, -1, "x"),
            row(true, true, -1, ""), // nested popup, no selectable child
        ];
        let c = ctx(&menus, &mv, &lv);
        let st_mid = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 1,
            sub1: 1,
            sel_mid: 1,
            ..Default::default()
        };
        let res = nav_key(&st_mid, NavKey::Enter, &c);
        assert_eq!(res.state.sub2, 1);
        assert_eq!(res.state.sel_leaf, -1);
        let res = nav_key(&res.state, NavKey::Left, &c);
        assert_eq!(res.state.sub2, -1);
        assert_eq!(res.state.sub1, 1);
    }

    #[test]
    fn type_ahead_normalizes_case_and_unicode() {
        // The needle is matched case-insensitively by this module
        // itself, not only by caller convention: an uppercase or
        // non-ASCII needle finds the same row a lowercase one does,
        // and a single typed character whose lowercase form expands
        // to two code points still cycles like any single character
        // instead of being mistaken for an extended prefix.
        let mut menus = seven_menus();
        menus[0] = vec![
            NavRow {
                text: "Save".into(),
                ..row(true, false, -1, "a")
            },
            NavRow {
                text: "Éclair".into(),
                ..row(true, false, -1, "b")
            },
            NavRow {
                text: "İstanbul".into(),
                ..row(true, false, -1, "c")
            },
            NavRow {
                text: "İzmir".into(),
                ..row(true, false, -1, "d")
            },
        ];
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: -1,
            ..Default::default()
        };
        assert_eq!(type_ahead(&st, "SA", &c).sel_drop, 0);
        assert_eq!(type_ahead(&st, "É", &c).sel_drop, 1);
        assert_eq!(type_ahead(&st, "é", &c).sel_drop, 1);
        // Repeated single-char needle cycles between the İ rows.
        let ns = type_ahead(&st, "İ", &c);
        assert_eq!(ns.sel_drop, 2);
        let ns = type_ahead(&ns, "İ", &c);
        assert_eq!(ns.sel_drop, 3);
        let ns = type_ahead(&ns, "İ", &c);
        assert_eq!(ns.sel_drop, 2);
        // Title level is case-insensitive too.
        let st_top = MenuNavState {
            menu_kb: true,
            sel_top: 0,
            ..Default::default()
        };
        assert_eq!(type_ahead(&st_top, "H", &c).open_index, 6);
    }

    #[test]
    fn type_ahead_matches_decomposed_and_precomposed_on_both_sides() {
        // The same visible label arrives decomposed from one
        // platform/IME and precomposed from another (a Recent file
        // name saved on macOS, Vietnamese stacked marks): both
        // sides decompose canonically, so either spelling typed
        // reaches either row — verbatim matching left the row
        // unreachable by the other spelling until the timeout.
        let mut menus = seven_menus();
        menus[0] = vec![
            NavRow {
                // Precomposed: "tiếng.mcr" with U+1EBF.
                text: "ti\u{1ebf}ng.mcr".into(),
                ..row(true, false, -1, "a")
            },
            NavRow {
                // Decomposed: "tiếng2.mcr" as e + circumflex + acute.
                text: "tie\u{302}\u{301}ng2.mcr".into(),
                ..row(true, false, -1, "b")
            },
            NavRow {
                // Hangul syllable U+AC01, precomposed.
                text: "\u{ac01} file".into(),
                ..row(true, false, -1, "c")
            },
            NavRow {
                text: "\u{fb01}le".into(),
                ..row(true, false, -1, "d")
            },
        ];
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: -1,
            ..Default::default()
        };
        // Decomposed needle (also in non-canonical mark order for
        // the second word below) finds the precomposed row, and a
        // precomposed needle finds the decomposed row.
        assert_eq!(type_ahead(&st, "tie\u{302}\u{301}", &c).sel_drop, 0);
        assert_eq!(type_ahead(&st, "ti\u{1ebf}ng2", &c).sel_drop, 1);
        // Case folds across the decomposition, half-precomposed
        // spellings included.
        assert_eq!(type_ahead(&st, "TIE\u{302}\u{301}", &c).sel_drop, 0);
        assert_eq!(type_ahead(&st, "ti\u{ea}\u{301}ng2", &c).sel_drop, 1);
        // A single decomposed letter is one typed unit: it cycles
        // between the two rows like its precomposed spelling,
        // instead of counting as an extended prefix that stays.
        let ns = type_ahead(&st, "e\u{302}\u{301}", &c);
        assert_eq!(ns.sel_drop, -1, "no row starts with the letter alone");
        let ns = type_ahead(&st, "ti\u{1ebf}", &c);
        assert_eq!(ns.sel_drop, 0);
        // Hangul: jamo needle finds the syllable row and the
        // syllable needle is a single unit.
        assert_eq!(type_ahead(&st, "\u{1100}\u{1161}\u{11a8}", &c).sel_drop, 2);
        assert!(!type_ahead_is_extended("\u{1100}\u{1161}\u{11a8}"));
        assert!(!type_ahead_is_extended("e\u{302}\u{301}"));
        assert!(!type_ahead_is_extended("\u{130}"));
        assert!(type_ahead_is_extended("ti\u{1ebf}"));
        assert!(type_ahead_is_extended("sa"));
        // Compatibility spellings stay distinct: decomposition is
        // canonical only, so "file" does not match the ﬁ row and
        // the exact spelling does.
        assert_eq!(type_ahead(&st, "file", &c).sel_drop, -1);
        assert_eq!(type_ahead(&st, "\u{fb01}le", &c).sel_drop, 3);
        // The fold itself: both spellings land on one form, space
        // separators still fold, and İ keeps its full-lowercase
        // expansion (plain "i" prefixes it, as pinned above).
        assert_eq!(
            fold_type_ahead_text("Ti\u{1ebf}ng"),
            fold_type_ahead_text("tie\u{302}\u{301}ng")
        );
        assert_eq!(fold_type_ahead_text("Save\u{00a0}as"), "save as");
        assert_eq!(fold_type_ahead_text("\u{130}"), "i\u{307}");
    }

    #[test]
    fn type_ahead_buffer_reopen_same_dropdown_starts_fresh() {
        // Close+reopen of the SAME dropdown restores the same
        // identity tuple, so identity/timeout alone would extend
        // the pre-close prefix ("s" then "a" after reopening
        // searching "sa"). The shell resets the buffer
        // synchronously on the open-state change; pin that the
        // reset makes the reopened dropdown start fresh even
        // well inside the 1s window, for each surface's identity
        // shape (menu / context / popup).
        use std::time::Duration;
        let t0 = std::time::Instant::now();

        let mut menu = TypeAheadBuffer::new();
        assert_eq!(menu.push("s", (0, -1, -1), t0).as_deref(), Some("s"));
        // Without the open-state reset the same identity extends —
        // this is the stale-reopen mechanism.
        assert_eq!(
            menu.push("a", (0, -1, -1), t0 + Duration::from_millis(50))
                .as_deref(),
            Some("sa")
        );
        menu.reset();
        assert_eq!(
            menu.push("a", (0, -1, -1), t0 + Duration::from_millis(100))
                .as_deref(),
            Some("a"),
            "reopened menu must not extend the pre-close prefix"
        );

        let mut context = TypeAheadBuffer::new();
        assert_eq!(context.push("d", (-1, -1), t0).as_deref(), Some("d"));
        context.reset();
        assert_eq!(
            context
                .push("e", (-1, -1), t0 + Duration::from_millis(50))
                .as_deref(),
            Some("e"),
            "reopened context menu must not extend the pre-close prefix"
        );

        let mut popup = TypeAheadBuffer::new();
        assert_eq!(popup.push("r", (0, -1, false), t0).as_deref(), Some("r"));
        popup.reset();
        assert_eq!(
            popup
                .push("e", (0, -1, false), t0 + Duration::from_millis(50))
                .as_deref(),
            Some("e"),
            "reopened popup must not extend the pre-close prefix"
        );
    }

    #[test]
    fn type_ahead_buffer_drops_invisible_set_and_keeps_script_context() {
        // Row labels escape or drop the shared invisible set, so
        // no label contains those chars verbatim: a typed one
        // (soft hyphen, bidi mark, tag char, Hangul filler,
        // braille blank, stray variation selector, ...) must not
        // enter the buffer, where it would poison the prefix
        // until the timeout, and an invisible-only event must
        // fall through unconsumed instead of flipping the menu
        // into keyboard mode. Script-context spelling the labels
        // keep verbatim stays typeable.
        use std::time::Duration;
        let t0 = std::time::Instant::now();
        let mut buf = TypeAheadBuffer::new();
        for invisible in [
            "\u{00ad}",
            "\u{034f}",
            "\u{061c}",
            "\u{17b4}",
            "\u{180e}",
            "\u{200b}",
            "\u{200e}",
            "\u{200f}",
            "\u{202e}",
            "\u{2061}",
            "\u{2060}",
            "\u{feff}",
            "\u{fff9}",
            "\u{e0067}",
            "\u{3164}",
            "\u{115f}",
            "\u{2800}",
            "\u{fe0f}",
            "\u{e0100}",
            " \u{fe0f}",
        ] {
            assert_eq!(
                buf.push(invisible, 0, t0),
                None,
                "{invisible:?} must fall through"
            );
        }
        // The invisible keys left no residue: the next visible
        // char starts the search, an invisible key mid-search
        // neither extends nor resets it, and one inside a
        // multi-char event drops out of the middle.
        assert_eq!(buf.push("s", 0, t0).as_deref(), Some("s"));
        assert_eq!(
            buf.push("\u{00ad}", 0, t0 + Duration::from_millis(50)),
            None
        );
        assert_eq!(
            buf.push("a\u{202e}v", 0, t0 + Duration::from_millis(100))
                .as_deref(),
            Some("sav")
        );

        // Kept as written, matching the labels: a variation
        // selector after its base, a flag tag sequence, braille
        // spacing, a Hangul filler beside a Hangul letter, and
        // joiners typed between letters as separate keystrokes.
        let mut buf = TypeAheadBuffer::new();
        assert_eq!(
            buf.push("\u{2764}\u{fe0f}", 0, t0).as_deref(),
            Some("\u{2764}\u{fe0f}")
        );
        buf.reset();
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(buf.push(england, 0, t0).as_deref(), Some(england));
        buf.reset();
        assert_eq!(
            buf.push("\u{2801}\u{2800}\u{2803}", 0, t0).as_deref(),
            Some("\u{2801}\u{2800}\u{2803}")
        );
        buf.reset();
        assert_eq!(
            buf.push("\u{3131}\u{3164}", 0, t0).as_deref(),
            Some("\u{3131}\u{3164}")
        );
        buf.reset();
        assert_eq!(buf.push("\u{645}", 0, t0).as_deref(), Some("\u{645}"));
        assert_eq!(
            buf.push("\u{200c}", 0, t0 + Duration::from_millis(50))
                .as_deref(),
            Some("\u{645}\u{200c}")
        );
        assert_eq!(
            buf.push("\u{62e}", 0, t0 + Duration::from_millis(100))
                .as_deref(),
            Some("\u{645}\u{200c}\u{62e}")
        );
        buf.reset();
        assert_eq!(buf.push("\u{1f468}", 0, t0).as_deref(), Some("\u{1f468}"));
        assert_eq!(
            buf.push("\u{200d}", 0, t0 + Duration::from_millis(50))
                .as_deref(),
            Some("\u{1f468}\u{200d}")
        );
        assert_eq!(
            buf.push("\u{1f469}", 0, t0 + Duration::from_millis(100))
                .as_deref(),
            Some("\u{1f468}\u{200d}\u{1f469}")
        );
        // A selector after a dropped zero-width char is stray in
        // the label rendering too, so it drops here as well.
        buf.reset();
        assert_eq!(buf.push("a\u{200b}\u{fe0f}", 0, t0).as_deref(), Some("a"));
    }

    #[test]
    fn type_ahead_recent_rows_match_on_displayed_label() {
        // The one dynamic menu label set (File > Recent) matches
        // on the displayed escaped label, not the verbatim path:
        // an escaped zero-width or tag char matches by its visible
        // `\u{...}` spelling, so a name carrying one stays
        // distinct from the plain name in the menu and reachable
        // by what is shown. An invisible key typed mid-search does
        // not break the match.
        use std::time::Duration;
        let t0 = std::time::Instant::now();
        let files = vec![
            "/tmp/sa\u{200b}ve.mcr".to_string(),
            "/tmp/sa\u{e0067}ve.mcr".to_string(),
        ];
        let mid = recent_rows(&files);
        assert_eq!(mid[0].text, "/tmp/sa\\u{200b}ve.mcr");
        assert_eq!(mid[1].text, "/tmp/sa\\u{e0067}ve.mcr");
        let menus = seven_menus();
        let l = vec![];
        let c = ctx(&menus, &mid, &l);
        // `drop()` row 3 is the popup row, so sub1 names it and
        // the mid level is the recent panel.
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: -1,
            ..Default::default()
        };

        let mut buf = TypeAheadBuffer::new();
        let needle = buf.push("/tmp/sa", (0, 0, -1), t0).unwrap();
        let ns = type_ahead(&st, &needle, &c);
        assert_eq!(ns.sel_mid, 0);
        // Invisible key: falls through, buffer untouched.
        assert_eq!(
            buf.push("\u{00ad}", (0, 0, -1), t0 + Duration::from_millis(50)),
            None
        );
        let needle = buf
            .push("\\u{200b}ve", (0, 0, -1), t0 + Duration::from_millis(100))
            .unwrap();
        assert_eq!(needle, "/tmp/sa\\u{200b}ve");
        assert_eq!(type_ahead(&ns, &needle, &c).sel_mid, 0);

        // The escaped spelling reaches the second row.
        buf.reset();
        let needle = buf.push("/tmp/sa\\u{e0067}v", (0, 0, -1), t0).unwrap();
        assert_eq!(type_ahead(&st, &needle, &c).sel_mid, 1);
    }

    #[test]
    fn type_ahead_space_separators_fold_on_both_sides() {
        // Labels spell blanks three ways: static menu labels use a
        // plain Space ("Save as..."), a Recent path can carry an
        // NBSP/ideographic space verbatim from the file name, and
        // the typed side can deliver a separator where the user
        // meant Space. All fold to one blank, so each spelling
        // reaches the others; a blank still only extends a live
        // search (the standalone Space key activates, and a lone
        // separator must fall through the same way).
        use std::time::Duration;
        let t0 = std::time::Instant::now();
        let mut buf = TypeAheadBuffer::new();
        for sep in [
            "\u{00a0}", "\u{1680}", "\u{2003}", "\u{202f}", "\u{205f}", "\u{3000}", " ",
        ] {
            assert_eq!(
                buf.push(sep, 0, t0),
                None,
                "{sep:?} must not start a search"
            );
        }
        // Mid-search a separator extends as a plain Space, and a
        // plain Space inside a multi-char event does too.
        assert_eq!(buf.push("save", 0, t0).as_deref(), Some("save"));
        assert_eq!(
            buf.push("\u{00a0}", 0, t0 + Duration::from_millis(50))
                .as_deref(),
            Some("save ")
        );
        assert_eq!(
            buf.push("as", 0, t0 + Duration::from_millis(100))
                .as_deref(),
            Some("save as")
        );
        buf.reset();
        assert_eq!(buf.push("save as", 0, t0).as_deref(), Some("save as"));
        buf.reset();
        assert_eq!(
            buf.push("\u{3000}save\u{2003}as", 0, t0).as_deref(),
            Some("save as")
        );

        // Recent rows: NBSP label, plain-Space label and
        // ideographic-space label are told apart only past the
        // blank, and every typed spelling crosses it.
        let files = vec![
            "/tmp/my\u{00a0}macro.mcr".to_string(),
            "/tmp/my other.mcr".to_string(),
            "/tmp/my\u{3000}third.mcr".to_string(),
        ];
        let mid = recent_rows(&files);
        let menus = seven_menus();
        let l = vec![];
        let c = ctx(&menus, &mid, &l);
        let st = MenuNavState {
            open_index: 0,
            sel_drop: 3,
            sub1: 3,
            sel_mid: -1,
            ..Default::default()
        };
        // Typed NBSP reaches the NBSP label...
        let mut buf = TypeAheadBuffer::new();
        let needle = buf.push("/tmp/my\u{00a0}m", (0, 0, -1), t0).unwrap();
        assert_eq!(needle, "/tmp/my m");
        assert_eq!(type_ahead(&st, &needle, &c).sel_mid, 0);
        // ...a typed plain Space (multi-char event) reaches it too,
        // and the ideographic-space label...
        buf.reset();
        let needle = buf.push("/tmp/my t", (0, 0, -1), t0).unwrap();
        assert_eq!(type_ahead(&st, &needle, &c).sel_mid, 2);
        // ...and a separator needle handed straight to matching
        // reaches the plain-Space label.
        assert_eq!(type_ahead(&st, "/tmp/my\u{202f}o", &c).sel_mid, 1);
        // A different blank position still does not match.
        assert_eq!(type_ahead(&st, "/tmp/my  m", &c).sel_mid, -1);
    }

    #[test]
    fn space_extends_live_type_ahead_but_activates_without_one() {
        // The standalone Space key is activation, so without the
        // shell offering it to the buffer first, typing a prefix
        // and pressing Space to cross the blank in "Play from
        // cursor" fired the highlighted row instead of extending
        // the search (Shift+Space, arriving as nav-char text,
        // already crossed it). Pin both sides: live search ->
        // blank extends and matching continues past it; no live
        // search (empty / expired / other dropdown) -> `None`,
        // buffer untouched, so the shell activates as before.
        use std::time::Duration;
        let t0 = std::time::Instant::now();
        let mut rows = drop();
        rows[0].text = "Play".to_string();
        rows[1].text = "Play from cursor".to_string();
        rows[4].text = "Pause".to_string();
        let mut menus = seven_menus();
        menus[0] = rows;
        let m = vec![];
        let l = vec![];
        let c = ctx(&menus, &m, &l);
        let st = MenuNavState {
            menu_kb: true,
            open_index: 0,
            sel_drop: 0,
            ..Default::default()
        };

        // No search yet: Space is not consumed by the buffer...
        let mut buf = TypeAheadBuffer::new();
        assert_eq!(buf.extend_with_space((0, -1, -1), t0), None);
        // ...and the activation it falls through to is unchanged.
        let res = nav_key(&st, NavKey::Space, &c);
        assert_eq!(res.activate, Some(("a".to_string(), 0)));

        // Live search: "play" lands on "Play"; Space extends to
        // "play " (only "Play from cursor" still matches) instead
        // of activating, and typing continues past the blank.
        assert_eq!(buf.push("play", (0, -1, -1), t0).as_deref(), Some("play"));
        let needle = buf
            .extend_with_space((0, -1, -1), t0 + Duration::from_millis(50))
            .unwrap();
        assert_eq!(needle, "play ");
        let ns = type_ahead(&st, &needle, &c);
        assert_eq!(ns.sel_drop, 1, "blank must cross to the longer label");
        let needle = buf
            .push("f", (0, -1, -1), t0 + Duration::from_millis(100))
            .unwrap();
        assert_eq!(needle, "play f");
        assert_eq!(type_ahead(&ns, &needle, &c).sel_drop, 1);
        // A second blank mid-search extends too (dead prefix, but
        // still consumed — same as a dead letter).
        assert_eq!(
            buf.extend_with_space((0, -1, -1), t0 + Duration::from_millis(150))
                .as_deref(),
            Some("play f ")
        );

        // Expired search: Space activates again, and the stale
        // prefix does not resurrect for the next letter.
        assert_eq!(
            buf.extend_with_space((0, -1, -1), t0 + Duration::from_millis(2000)),
            None
        );
        assert_eq!(
            buf.push("p", (0, -1, -1), t0 + Duration::from_millis(2050))
                .as_deref(),
            Some("p")
        );

        // A different dropdown's identity: the previous search is
        // not live here, so Space activates there too.
        assert_eq!(
            buf.extend_with_space((1, -1, -1), t0 + Duration::from_millis(2100)),
            None
        );
        // After a nav-key reset the same holds even in-window.
        buf.reset();
        assert_eq!(
            buf.extend_with_space((0, -1, -1), t0 + Duration::from_millis(2150)),
            None
        );
    }

    /// Alt is a modifier first and a menu-mode key second: the
    /// desktop UI activates the menu bar when Alt is RELEASED with no
    /// other key in between. Toggling on Alt key-DOWN left menu
    /// mode stuck on after Alt+Tab / a configured Alt+hotkey chord
    /// (arrows then navigated the menu instead of the command
    /// list), and holding Alt auto-repeated the toggle. F10 has
    /// the same repeat problem on its press-side toggle.
    #[test]
    fn alt_menu_mode_toggles_on_release_not_chord_or_repeat() {
        crate::ui_test_harness::run_on_ui_thread(
            alt_menu_mode_toggles_on_release_not_chord_or_repeat_body,
        );
    }

    fn alt_menu_mode_toggles_on_release_not_chord_or_repeat_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        let codes = std::rc::Rc::new(std::cell::RefCell::new(Vec::<i32>::new()));
        {
            let codes = codes.clone();
            win.on_menu_nav_key(move |code| codes.borrow_mut().push(code));
        }
        win.on_chord_action(|_, _, _, _, _| "".into());
        win.show().unwrap();
        pump();
        win.invoke_focus_command_list();
        pump();
        fn press(win: &crate::MainWindow, text: slint::SharedString) {
            win.window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        fn release(win: &crate::MainWindow, text: slint::SharedString) {
            win.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        // Alt+Tab (window switch): no menu-mode toggle may fire.
        press(&win, Key::Alt.into());
        press(&win, Key::Tab.into());
        release(&win, Key::Tab.into());
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[] as &[i32],
            "Alt+Tab must not toggle menu mode"
        );
        // Mouse input while Alt is held is also intervening input:
        // Alt+click (here over the command list) must not enter
        // menu mode when Alt is then released, and neither may
        // Alt+wheel or Alt+another modifier (Shift).
        fn click(win: &crate::MainWindow) {
            use slint::platform::PointerEventButton;
            let position = slint::LogicalPosition::new(200.0, 300.0);
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
        }
        press(&win, Key::Alt.into());
        click(&win);
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[] as &[i32],
            "Alt+click must not toggle menu mode on Alt release"
        );
        press(&win, Key::Alt.into());
        win.window().dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(200.0, 300.0),
            delta_x: 0.0,
            delta_y: -120.0,
        });
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[] as &[i32],
            "Alt+wheel must not toggle menu mode on Alt release"
        );
        press(&win, Key::Alt.into());
        press(&win, Key::Shift.into());
        release(&win, Key::Shift.into());
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[] as &[i32],
            "Alt+Shift must not toggle menu mode on Alt release"
        );
        // Bare Alt press+release toggles exactly once, even with
        // auto-repeat presses while held.
        press(&win, Key::Alt.into());
        press(&win, Key::Alt.into());
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[6],
            "bare Alt must toggle menu mode once, on release"
        );
        // F10 toggles on press but auto-repeat must not re-toggle
        // (a mouse click while F10 is held must not clear the
        // latch either); a fresh press after release toggles again.
        press(&win, Key::F10.into());
        click(&win);
        press(&win, Key::F10.into());
        release(&win, Key::F10.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[6, 7],
            "held F10 must toggle menu mode once"
        );
        press(&win, Key::F10.into());
        release(&win, Key::F10.into());
        pump();
        assert_eq!(codes.borrow().as_slice(), &[6, 7, 7]);
        // Wheel over an OPEN dropdown is intervening mouse input
        // too: the Edit panel is taller than its clamped height,
        // so its Flickable consumes the scroll before it can reach
        // the click-catcher's `scroll-event` — releasing Alt must
        // not collapse the dropdown into phantom menu mode.
        win.set_menu_open_index(1);
        pump();
        press(&win, Key::Alt.into());
        win.window().dispatch_event(WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(150.0, 150.0),
            delta_x: 0.0,
            delta_y: -120.0,
        });
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[6, 7, 7],
            "Alt+wheel over an open dropdown must not toggle menu mode"
        );
        win.hide().unwrap();
    }

    /// Window deactivation (Alt+Tab / click into another app) must
    /// not leave menu-mode state latched: a bare Alt pressed here,
    /// released in the other app, then Alt+Tab back (Alt release
    /// lands here with no Alt press here) must not toggle menu
    /// mode; an F10 release missed while inactive must not swallow
    /// the next F10 press; and an open dropdown / menu mode /
    /// context menu light-dismisses like the desktop UI instead of
    /// staying armed under the other app.
    #[test]
    fn menu_mode_state_clears_on_window_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            menu_mode_state_clears_on_window_deactivation_body,
        );
    }

    fn menu_mode_state_clears_on_window_deactivation_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        let codes = std::rc::Rc::new(std::cell::RefCell::new(Vec::<i32>::new()));
        {
            let codes = codes.clone();
            win.on_menu_nav_key(move |code| codes.borrow_mut().push(code));
        }
        win.on_chord_action(|_, _, _, _, _| "".into());
        win.show().unwrap();
        pump();
        win.invoke_focus_command_list();
        pump();
        fn press(win: &crate::MainWindow, text: slint::SharedString) {
            win.window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        fn release(win: &crate::MainWindow, text: slint::SharedString) {
            win.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        fn set_active(win: &crate::MainWindow, active: bool) {
            win.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(active));
        }
        // Bare Alt armed here, window deactivated before the
        // release, reactivated while Alt is held again (Alt+Tab
        // back): the Alt release that lands here is not a bare
        // Alt press+release in this window.
        press(&win, Key::Alt.into());
        set_active(&win, false);
        pump();
        set_active(&win, true);
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[] as &[i32],
            "stale Alt pending must not toggle menu mode after refocus"
        );
        // F10 latch: release missed while inactive must not
        // swallow the next F10 press after refocus.
        press(&win, Key::F10.into());
        pump();
        assert_eq!(codes.borrow().as_slice(), &[7]);
        set_active(&win, false);
        pump();
        set_active(&win, true);
        press(&win, Key::F10.into());
        release(&win, Key::F10.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[7, 7],
            "F10 after refocus must toggle, not be swallowed by a stale latch"
        );
        // Open dropdown + menu mode + context menu dismiss on
        // deactivation instead of staying armed.
        win.set_menu_kb(true);
        win.set_menu_open_index(1);
        win.set_context_menu_visible(true);
        pump();
        set_active(&win, false);
        pump();
        assert!(!win.get_menu_kb(), "menu mode must end on deactivation");
        assert_eq!(
            win.get_menu_open_index(),
            -1,
            "open dropdown must close on deactivation"
        );
        assert!(
            !win.get_context_menu_visible(),
            "context menu must close on deactivation"
        );
        set_active(&win, true);
        pump();
        // Bare Alt still toggles after a deactivate/reactivate
        // cycle (the clear must not break the normal path).
        press(&win, Key::Alt.into());
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(codes.borrow().as_slice(), &[7, 7, 6]);
        win.hide().unwrap();
    }

    /// Deactivation must also clear menu-mode state when the
    /// command list was never explicitly focused (the shell
    /// focuses it after the startup gate, but the window can be
    /// shown / restored without that call, and an accessible
    /// action can open a dropdown before any click): Slint
    /// delivers `WindowActiveChanged` only to the current focus
    /// item, so with no focus holder the Alt pending flag, the
    /// F10 latch and every open menu surface stayed armed under
    /// the other app — and bare Alt/F10 were dead keys because
    /// key events go nowhere without a focus item. The `kb`
    /// scope therefore takes initial focus; this pins that path
    /// (the list is never focused here).
    #[test]
    fn menu_mode_state_clears_on_deactivation_without_list_focus() {
        crate::ui_test_harness::run_on_ui_thread(
            menu_mode_state_clears_on_deactivation_without_list_focus_body,
        );
    }

    fn menu_mode_state_clears_on_deactivation_without_list_focus_body() {
        use slint::platform::{Key, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        let codes = std::rc::Rc::new(std::cell::RefCell::new(Vec::<i32>::new()));
        {
            let codes = codes.clone();
            win.on_menu_nav_key(move |code| codes.borrow_mut().push(code));
        }
        win.on_chord_action(|_, _, _, _, _| "".into());
        win.show().unwrap();
        pump();
        // NOTE: no `invoke_focus_command_list` — the `kb` scope
        // must be the focus holder on its own.
        fn press(win: &crate::MainWindow, text: slint::SharedString) {
            win.window()
                .dispatch_event(WindowEvent::KeyPressed { text });
        }
        fn release(win: &crate::MainWindow, text: slint::SharedString) {
            win.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        fn set_active(win: &crate::MainWindow, active: bool) {
            win.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(active));
        }
        // Open dropdown + menu mode + context menu dismiss on
        // deactivation instead of staying armed.
        win.set_menu_kb(true);
        win.set_menu_open_index(1);
        win.set_context_menu_visible(true);
        pump();
        set_active(&win, false);
        pump();
        assert!(!win.get_menu_kb(), "menu mode must end on deactivation");
        assert_eq!(
            win.get_menu_open_index(),
            -1,
            "open dropdown must close on deactivation"
        );
        assert!(
            !win.get_context_menu_visible(),
            "context menu must close on deactivation"
        );
        set_active(&win, true);
        pump();
        // Bare Alt armed here, released in the other app, then
        // Alt+Tab back: the release landing here must not toggle.
        press(&win, Key::Alt.into());
        set_active(&win, false);
        pump();
        set_active(&win, true);
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[] as &[i32],
            "stale Alt pending must not toggle menu mode after refocus"
        );
        // F10 latch: release missed while inactive must not
        // swallow the next F10 press after refocus.
        press(&win, Key::F10.into());
        pump();
        assert_eq!(codes.borrow().as_slice(), &[7]);
        set_active(&win, false);
        pump();
        set_active(&win, true);
        press(&win, Key::F10.into());
        release(&win, Key::F10.into());
        pump();
        assert_eq!(
            codes.borrow().as_slice(),
            &[7, 7],
            "F10 after refocus must toggle, not be swallowed by a stale latch"
        );
        // Bare Alt still toggles in this focus state (the clear
        // must not break the normal path, and Alt must not be a
        // dead key just because the list was never focused).
        press(&win, Key::Alt.into());
        release(&win, Key::Alt.into());
        pump();
        assert_eq!(codes.borrow().as_slice(), &[7, 7, 6]);
        win.hide().unwrap();
    }

    /// Deactivation mid-press on the command-list scrollbar arrow
    /// must end the hold-to-repeat: Slint synthesizes no pointer
    /// cancel on deactivation, and the button-up lands in the
    /// other app, so the repeat timers (gated only on the latched
    /// action) kept line-scrolling the list while the window was
    /// inactive — and kept going after Alt+Tab back until the
    /// scrollbar was clicked again. The desktop UI loses capture
    /// on deactivation and the repeat stops; a fresh press is
    /// required to scroll again.
    #[test]
    fn scrollbar_hold_repeat_stops_on_window_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            scrollbar_hold_repeat_stops_on_window_deactivation_body,
        );
    }

    fn scrollbar_hold_repeat_stops_on_window_deactivation_body() {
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
        let win = crate::MainWindow::new().unwrap();
        win.on_chord_action(|_, _, _, _, _| "".into());
        let rows: Vec<crate::CommandRow> = (0..200)
            .map(|i| crate::CommandRow {
                name: format!("DELAY {i}").into(),
                col2: Default::default(),
                col3: Default::default(),
                col4: Default::default(),
                icon: slint::Image::default(),
                color: slint::Color::from_rgb_u8(0, 0, 0),
                detail_color: slint::Color::from_rgb_u8(0, 0, 0),
                indent: 0,
                selected: false,
            })
            .collect();
        win.set_command_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        win.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                892.0, 698.0,
            )));
        win.show().unwrap();
        wait(100);
        win.invoke_focus_command_list();
        wait(100);
        // Scroll-down arrow at the preferred 892x698 size: caption
        // 32 + menu 24 + toolbar 34, list inset y+5, header 21,
        // viewport 579 — the arrow occupies y 678..695; the track
        // is x 867..884 with the press zone clear of the 8px
        // resize borders (x < 884, y < 690).
        let arrow = slint::LogicalPosition::new(871.0, 686.0);
        let press_arrow = |win: &crate::MainWindow| {
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position: arrow,
                button: PointerEventButton::Left,
            });
        };
        let release_arrow = |win: &crate::MainWindow| {
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position: arrow,
                button: PointerEventButton::Left,
            });
        };
        press_arrow(&win);
        wait(60);
        let stepped = win.get_command_list_scroll_y();
        assert!(
            stepped > 0.0,
            "arrow press must line-scroll once, scroll-y={stepped}"
        );
        // Deactivate mid-hold (Alt+Tab while holding); the
        // button-up is never delivered here. Well past the 200ms
        // repeat delay + several 50ms repeats, the scroll offset
        // must not have moved again.
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        wait(700);
        assert_eq!(
            win.get_command_list_scroll_y(),
            stepped,
            "hold-repeat must stop on deactivation, not keep scrolling"
        );
        // Reactivation must not resume the latched repeat either.
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(400);
        assert_eq!(
            win.get_command_list_scroll_y(),
            stepped,
            "hold-repeat must not resume after reactivation"
        );
        release_arrow(&win);
        wait(60);
        // A fresh press still repeats while held, and releasing
        // still stops it (the clear must not break the normal
        // hold path).
        press_arrow(&win);
        wait(700);
        let held = win.get_command_list_scroll_y();
        assert!(
            held > stepped + 17.0,
            "fresh hold must repeat past one line, scroll-y={held} stepped={stepped}"
        );
        release_arrow(&win);
        wait(400);
        assert_eq!(
            win.get_command_list_scroll_y(),
            held,
            "release must stop the repeat"
        );
        win.hide().unwrap();
    }

    /// Deactivation mid thumb-drag on the command-list scrollbar
    /// must end the drag: the button-up lands in the other app,
    /// so plain pointer movement after Alt+Tab back must not
    /// keep dragging the thumb with no button held.
    #[test]
    fn scrollbar_thumb_drag_stops_on_window_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            scrollbar_thumb_drag_stops_on_window_deactivation_body,
        );
    }

    fn scrollbar_thumb_drag_stops_on_window_deactivation_body() {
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
        let win = crate::MainWindow::new().unwrap();
        win.on_chord_action(|_, _, _, _, _| "".into());
        let rows: Vec<crate::CommandRow> = (0..200)
            .map(|i| crate::CommandRow {
                name: format!("DELAY {i}").into(),
                col2: Default::default(),
                col3: Default::default(),
                col4: Default::default(),
                icon: slint::Image::default(),
                color: slint::Color::from_rgb_u8(0, 0, 0),
                detail_color: slint::Color::from_rgb_u8(0, 0, 0),
                indent: 0,
                selected: false,
            })
            .collect();
        win.set_command_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        win.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                892.0, 698.0,
            )));
        win.show().unwrap();
        wait(100);
        win.invoke_focus_command_list();
        wait(100);
        // Thumb at the top of the track (see the arrow geometry
        // above): track x 867..884, thumb y ~133..232.
        let press = |win: &crate::MainWindow, y: f32| {
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position: slint::LogicalPosition::new(871.0, y),
                button: PointerEventButton::Left,
            });
        };
        let release = |win: &crate::MainWindow, y: f32| {
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(871.0, y),
                button: PointerEventButton::Left,
            });
        };
        let moved = |win: &crate::MainWindow, y: f32| {
            win.window().dispatch_event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(871.0, y),
            });
        };
        press(&win, 150.0);
        wait(60);
        moved(&win, 400.0);
        wait(60);
        let dragged = win.get_command_list_scroll_y();
        assert!(
            dragged > 100.0,
            "thumb drag must scroll, scroll-y={dragged}"
        );
        // Deactivate mid-drag; the button-up is never delivered.
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        wait(100);
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(100);
        moved(&win, 180.0);
        wait(60);
        assert_eq!(
            win.get_command_list_scroll_y(),
            dragged,
            "thumb drag must not resume on plain movement after deactivation"
        );
        release(&win, 180.0);
        wait(60);
        // A fresh thumb drag still scrolls, and releasing ends it.
        // The thumb now sits at the dragged offset (y ~383..482).
        press(&win, 400.0);
        wait(60);
        moved(&win, 200.0);
        wait(60);
        let fresh = win.get_command_list_scroll_y();
        assert!(
            fresh < dragged - 100.0,
            "fresh thumb drag must scroll back, scroll-y={fresh} dragged={dragged}"
        );
        release(&win, 200.0);
        wait(60);
        moved(&win, 400.0);
        wait(60);
        assert_eq!(
            win.get_command_list_scroll_y(),
            fresh,
            "release must end the thumb drag"
        );
        win.hide().unwrap();
    }

    /// Caption drag latch on deactivation: a left press on the
    /// caption arms `cap-press-armed`, and the first move while
    /// armed hands the window drag to the platform. Alt+Tab
    /// while holding the caption means the button-up lands in
    /// the other app and is never delivered here, so without a
    /// deactivation clear the latch stayed armed and the first
    /// plain hover move over the caption after returning
    /// started a window drag with no button held.
    #[test]
    fn caption_drag_latch_stops_on_window_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            caption_drag_latch_stops_on_window_deactivation_body,
        );
    }

    fn caption_drag_latch_stops_on_window_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        use std::cell::Cell;
        use std::rc::Rc;
        fn wait(ms: u64) {
            let step = 20;
            for _ in 0..(ms / step) {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(step));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        win.on_chord_action(|_, _, _, _, _| "".into());
        let drags = Rc::new(Cell::new(0));
        {
            let drags = Rc::clone(&drags);
            win.on_caption_drag_begin(move || drags.set(drags.get() + 1));
        }
        win.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                892.0, 698.0,
            )));
        win.show().unwrap();
        wait(100);
        win.invoke_focus_command_list();
        wait(100);
        // Caption bar (32px tall), clear of the caption buttons.
        // Moves are 2px: a larger move crosses WindowMoveArea's
        // own drag threshold on Linux and is consumed by the
        // native window move before the TouchArea sees it.
        let caption = slint::LogicalPosition::new(400.0, 16.0);
        win.window().dispatch_event(WindowEvent::PointerPressed {
            position: caption,
            button: PointerEventButton::Left,
        });
        wait(60);
        // Deactivate mid-press; the button-up is never delivered
        // to this window. Reactivate and hover-move over the
        // caption: no drag may begin without a fresh press.
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        wait(60);
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(60);
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(402.0, 16.0),
        });
        wait(60);
        assert_eq!(
            drags.get(),
            0,
            "plain hover after deactivation must not begin a caption drag"
        );
        // A fresh press + move still begins the drag exactly once.
        win.window().dispatch_event(WindowEvent::PointerPressed {
            position: caption,
            button: PointerEventButton::Left,
        });
        wait(60);
        win.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(402.0, 16.0),
        });
        wait(60);
        assert_eq!(drags.get(), 1, "fresh caption press+move must drag");
        win.window().dispatch_event(WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(402.0, 16.0),
            button: PointerEventButton::Left,
        });
        wait(60);
        win.hide().unwrap();
    }

    /// Deactivation mid caption-button press must cancel the
    /// press, like the DlgButton latch: caption buttons have no
    /// key scope, and Slint keeps their TouchArea pressed across
    /// deactivation (button-up in the other app), so a release
    /// over Close after Alt+Tab back closed the window with no
    /// fresh press. The main window's deactivation funnel
    /// (`dismiss-on-deactivation`, reported by the kb scope /
    /// command list) must clear the caption press latch.
    #[test]
    fn caption_button_press_does_not_survive_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            caption_button_press_does_not_survive_deactivation_body,
        );
    }

    fn caption_button_press_does_not_survive_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        use std::cell::Cell;
        use std::rc::Rc;
        fn wait(ms: u64) {
            let step = 20;
            for _ in 0..(ms / step) {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(step));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        win.on_chord_action(|_, _, _, _, _| "".into());
        let closes = Rc::new(Cell::new(0));
        {
            let closes = Rc::clone(&closes);
            win.on_caption_close(move || closes.set(closes.get() + 1));
        }
        win.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                892.0, 698.0,
            )));
        win.show().unwrap();
        wait(100);
        win.invoke_focus_command_list();
        wait(100);
        // Close caption button: rightmost 46x32 of the caption.
        let close = slint::LogicalPosition::new(892.0 - 23.0, 16.0);
        let press = |win: &crate::MainWindow| {
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position: close,
                button: PointerEventButton::Left,
            });
            wait(60);
        };
        let release = |win: &crate::MainWindow| {
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position: close,
                button: PointerEventButton::Left,
            });
            wait(60);
        };
        // Press, Alt+Tab away and back, release over Close with
        // no fresh press: must not close.
        press(&win);
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        wait(60);
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(60);
        release(&win);
        assert_eq!(
            closes.get(),
            0,
            "stale release after deactivation must not fire caption Close"
        );
        // A fresh press after returning still closes once, and a
        // normal click closes again.
        press(&win);
        release(&win);
        assert_eq!(
            closes.get(),
            1,
            "fresh press after deactivation must still fire caption Close"
        );
        press(&win);
        release(&win);
        assert_eq!(closes.get(), 2, "normal caption Close click must fire");
        win.hide().unwrap();
    }

    /// Deactivation mid palette-rail press must cancel the press,
    /// like the caption-button latch: the rail buttons have no key
    /// scope, and Slint keeps their TouchArea pressed across
    /// deactivation (button-up in the other app), so a release
    /// over a plain rail button after Alt+Tab back inserted its
    /// command with no fresh press. The main window's
    /// deactivation funnel (`dismiss-on-deactivation`) must clear
    /// the rail press latch. (The rail popups already dismiss on
    /// deactivation, so their rows cannot go stale this way.)
    #[test]
    fn palette_rail_press_does_not_survive_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            palette_rail_press_does_not_survive_deactivation_body,
        );
    }

    fn palette_rail_press_does_not_survive_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        use std::cell::Cell;
        use std::rc::Rc;
        fn wait(ms: u64) {
            let step = 20;
            for _ in 0..(ms / step) {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(step));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        win.on_chord_action(|_, _, _, _, _| "".into());
        let inserts = Rc::new(Cell::new(0));
        {
            let inserts = Rc::clone(&inserts);
            win.on_insert_command(move |_| inserts.set(inserts.get() + 1));
        }
        // One plain (kind 0) rail button.
        win.set_palette_entries(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::PaletteEntry {
                kind: 0,
                label: "Delay".into(),
                icon: slint::Image::default(),
                tip: "".into(),
                action: "insert.delay".into(),
                menu_height: 0,
                menu_width: 0,
                top_offset: 0,
                spec_index: 0,
                children: slint::ModelRc::new(slint::VecModel::from(
                    Vec::<crate::PaletteChild>::new(),
                )),
            },
        ])));
        win.set_palette_entries_height(31.0);
        win.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                892.0, 698.0,
            )));
        win.show().unwrap();
        wait(100);
        win.invoke_focus_command_list();
        wait(100);
        // First rail row: caption 32 + menu strip 24 + toolbar 34
        // puts the rail top at y=90, its column inset 5px, first
        // 31px row centred ~y=110; the row TouchArea spans
        // x 9..40 (left resize-border exclusion).
        let row = slint::LogicalPosition::new(20.0, 110.0);
        let press = |win: &crate::MainWindow| {
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position: row,
                button: PointerEventButton::Left,
            });
            wait(60);
        };
        let release = |win: &crate::MainWindow| {
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position: row,
                button: PointerEventButton::Left,
            });
            wait(60);
        };
        // Press, Alt+Tab away and back, release over the rail
        // button with no fresh press: must not insert.
        press(&win);
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        wait(60);
        win.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(60);
        release(&win);
        assert_eq!(
            inserts.get(),
            0,
            "stale release after deactivation must not insert from the palette rail"
        );
        // A fresh press after returning still inserts once, and a
        // normal click inserts again.
        press(&win);
        release(&win);
        assert_eq!(
            inserts.get(),
            1,
            "fresh press after deactivation must still insert from the palette rail"
        );
        press(&win);
        release(&win);
        assert_eq!(inserts.get(), 2, "normal palette rail click must insert");
        win.hide().unwrap();
    }

    /// Deactivation mid toolbar / menu-strip press must cancel
    /// the press, like the caption-button and palette-rail
    /// latches: those buttons take no keyboard focus, and Slint
    /// keeps their TouchArea pressed across deactivation
    /// (button-up in the other app), so a release over RECORD
    /// after Alt+Tab back started recording, a release over a
    /// caret opened its dropdown, and a release over a menu
    /// title opened that menu — all with no fresh press. The
    /// main window's deactivation funnel
    /// (`dismiss-on-deactivation`) must clear these latches too.
    #[test]
    fn toolbar_and_menu_strip_press_do_not_survive_deactivation() {
        crate::ui_test_harness::run_on_ui_thread(
            toolbar_and_menu_strip_press_do_not_survive_deactivation_body,
        );
    }

    fn toolbar_and_menu_strip_press_do_not_survive_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        use std::cell::RefCell;
        use std::rc::Rc;
        fn wait(ms: u64) {
            let step = 20;
            for _ in 0..(ms / step) {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(step));
            }
            slint::platform::update_timers_and_animations();
        }
        let win = crate::MainWindow::new().unwrap();
        win.on_chord_action(|_, _, _, _, _| "".into());
        let actions: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        {
            let actions = Rc::clone(&actions);
            win.on_toolbar_action(move |id| actions.borrow_mut().push(id.to_string()));
        }
        // PLAY and the carets are disabled on an empty list.
        win.set_has_commands(true);
        win.window()
            .set_size(slint::WindowSize::Logical(slint::LogicalSize::new(
                892.0, 698.0,
            )));
        win.show().unwrap();
        wait(100);
        win.invoke_focus_command_list();
        wait(100);
        // Caption 32 + menu strip 24 puts the toolbar at y 56..90
        // (buttons centred ~y=73): RECORD x 0..96, its caret
        // x 97..115, PLAY x 122..195, Settings x 220..299. The
        // File title spans x 9..46 in the strip at y 32..56.
        let record = slint::LogicalPosition::new(48.0, 73.0);
        let caret = slint::LogicalPosition::new(106.0, 73.0);
        let settings = slint::LogicalPosition::new(260.0, 73.0);
        let file = slint::LogicalPosition::new(27.0, 44.0);
        let press = |win: &crate::MainWindow, at| {
            win.window().dispatch_event(WindowEvent::PointerPressed {
                position: at,
                button: PointerEventButton::Left,
            });
            wait(60);
        };
        let release = |win: &crate::MainWindow, at| {
            win.window().dispatch_event(WindowEvent::PointerReleased {
                position: at,
                button: PointerEventButton::Left,
            });
            wait(60);
        };
        let stale_release = |win: &crate::MainWindow, at| {
            press(win, at);
            win.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(false));
            wait(60);
            win.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            wait(60);
            release(win, at);
        };
        // Stale releases fire nothing and open nothing.
        stale_release(&win, record);
        assert!(
            actions.borrow().is_empty(),
            "stale release after deactivation must not fire RECORD: {:?}",
            actions.borrow()
        );
        stale_release(&win, settings);
        assert!(
            actions.borrow().is_empty(),
            "stale release after deactivation must not fire Settings: {:?}",
            actions.borrow()
        );
        stale_release(&win, caret);
        assert_eq!(
            win.get_open_menu(),
            -1,
            "stale release after deactivation must not open the caret dropdown"
        );
        stale_release(&win, file);
        assert_eq!(
            win.get_menu_open_index(),
            -1,
            "stale release after deactivation must not open the File menu"
        );
        // Fresh presses after returning still work.
        press(&win, record);
        release(&win, record);
        assert_eq!(actions.borrow().as_slice(), ["record"]);
        press(&win, caret);
        release(&win, caret);
        assert_eq!(
            win.get_open_menu(),
            0,
            "fresh caret press after deactivation must open its dropdown"
        );
        press(&win, file);
        release(&win, file);
        assert_eq!(
            win.get_menu_open_index(),
            0,
            "fresh File press after deactivation must open the menu"
        );
        win.hide().unwrap();
    }
}
