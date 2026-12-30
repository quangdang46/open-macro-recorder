//! Glue between [`openrecorder_engine::collection::MacroCommandsCollection`]
//! and `ui/command_list.slint` — the implementation of `MainForm.RefreshGrid` plus
//! each command's `FormatListItemInternal`/`ListItemColor` and
//! `MacroCommand.FormatListItem` (there is no the specification;
//! `InitializeComponent` is inline in the specification).
//!
//! Row model: the generated [`crate::CommandRow`] struct (re-exported by
//! `main_window.rs`). Selection state lives in the
//! `selected` flag — Slint can't iterate a model to recompute multi-select,
//! so clicks arrive via `selection-changed(index, ctrl, shift)` and the
//! parent applies [`click_selection`] + [`apply_selection`].
//!
//! spec-faithful details preserved here:
//! - column 0 is `command_name()`; `describe()[0]` is IGNORED (it drifted
//!   from CommandName in several commands — see cross-platform design the specification).
//! - detail columns are `describe()[1..=3]`, missing entries -> "".
//! - `EndIf`/`EndRepeat` dedent BEFORE their own row is measured, `If`/
//!   `Repeat` indent AFTER theirs (so END IF aligns with its IF).
//! - colors: Delay -> GrayText (WaitForCursor stays Red — it is not a
//!   DelayCommand), Mouse -> RGB(0,128,0),
//!   Keyboard -> Blue, everything else -> Red. Detail columns inherit the
//!   same color — reference pixels show red commands render ALL columns red
//!   (the desktop UI subitems take the item's ForeColor unless overridden, and
//!   the specified only overrides them to the same colour).
//! - icons: `iconNN.png` (16x16) per the `FormatListItemInternal` type switch,
//!   matched here by `command_name()` since trait objects can't downcast.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use openrecorder_engine::collection::MacroCommandsCollection;
use openrecorder_engine::command::{CommandKind, ItemColor, SharedCommand};
use slint::{Color, SharedString};

use crate::CommandRow;

/// `SystemColors.GrayText` — the desktop UI default is RGB(109,109,109) (#6d6d6d).
/// darker than `Color::Gray` (#808080) which the Avalonia port approximated.
const GRAY_TEXT: Color = Color::from_rgb_u8(0x6d, 0x6d, 0x6d);
const DETAIL_BLACK: Color = Color::from_rgb_u8(0, 0, 0);

// `MacroCommand.ListItemColor` returns the pure .NET values — Color.Red
// (255,0,0), Color.Blue (0,0,255), Color.FromArgb(0,128,0). Wine's display
// pipeline shifts these on a wide-gamut panel (measured reference glyph
// pixels read 238,46,20 / 0,14,246 / 41,114,28), but that is a Wine render
// artifact, not the app's colour: real Windows GDI and the cross-platform design port
// both use the pure values, so we do too.
const RED_TXT: Color = Color::from_rgb_u8(255, 0, 0);
const BLUE_TXT: Color = Color::from_rgb_u8(0, 0, 255);
const GREEN_TXT: Color = Color::from_rgb_u8(0, 128, 0);

/// `MacroCommand.ListItemColor` -> slint color.
fn item_color_slint(kind: ItemColor) -> Color {
    match kind {
        ItemColor::Gray => GRAY_TEXT,
        ItemColor::Green => GREEN_TXT,
        ItemColor::Blue => BLUE_TXT,
        ItemColor::Red => RED_TXT,
    }
}

/// The `FormatListItemInternal`/`CmdImageIndex` switches on command TYPE; the Rust trait
/// object only exposes `command_name()`, which is unique per command class,
/// so the same mapping is expressed on names. `-1` = no icon (e.g. STUB).
fn icon_index_for(command_name: &str) -> i32 {
    match command_name {
        "PLAY MACRO" => 1,
        "MOUSE" => 3,
        "KEYBOARD" => 4,
        "BREAKPOINT" | "PAUSE PLAYBACK" => 5,
        "LABEL" => 6,
        "GOTO" => 7,
        "WAIT FOR WINDOW" => 8,
        "MESSAGE BOX" => 9,
        "OPEN FILE" => 10,
        "OPEN URL" => 11,
        "TYPE DATE" | "TYPE ENVIRONMENT" | "TYPE TEXT" => 12,
        "CLEAR CLIPBOARD" => 15,
        "COPY FILE" | "INCREMENT CLIPBOARD" | "PASTE" | "SET CLIPBOARD" => 16,
        "SHUTDOWN" => 18,
        "CLOSE WINDOW" => 19,
        "MOVE WINDOW" | "SWITCH TO WINDOW" => 21,
        "WAIT FOR USER" => 24,
        "ELSE"
        | "END IF"
        | "IF CLIPBOARD EQUALS"
        | "IF ITERATION EQUALS"
        | "IF FILE EXISTS"
        | "IF MESSAGE"
        | "IF PIXEL COLOR EQUALS"
        | "IF PROCESS EXISTS"
        | "IF WINDOW EXISTS"
        | "IF WINDOW IN FOCUS" => 25,
        "DELETE FILE" => 27,
        "DELAY" | "WAIT FOR CURSOR" => 28,
        "END REPEAT" | "EXIT LOOP" | "REPEAT" => 29,
        "DIAL-UP/VPN" => 30,
        "FIND PIXEL" | "IF PIXEL FOUND" => 31,
        "WAIT FOR PROCESS" => 32,
        "COMMENT" => 33,
        "FIND IMAGE" | "IF IMAGE" => 34,
        "RUN CSHARP" => 35,
        _ => -1,
    }
}

/// `CmdImageIndex` + `ImgIndex`: `icon{idx:D2}.png` from
/// `assets/recorder/Icons`, 16x16. Missing file -> empty image (`ImgIndex`
/// returns -1 and the item simply shows no icon).
///
/// The reference never re-reads icon files per row: `MainForm` embeds all 36
/// images ONCE in the `imgListCmd` `ImageList` (`imgListCmd.ImageStream` in
/// `InitializeComponentthe specificationListViewItem` only
/// stores an integer `ImageIndex` — comctl32 paints from the already-decoded
/// image list. The Rust port's `CommandRow.icon` is an `slint::Image`, so the
/// equivalent is a decoded-image cache keyed by the SAME index the specified
/// `ImageIndex` uses. Without it every `rows_from_collection` pass called
/// a decode per row (and, before the embedded-asset fix, an
/// `Image::load_from_path` against the build machine's source tree,
/// which does not exist on a user's machine at all).
fn icon_for(command_name: &str) -> slint::Image {
    let index = icon_index_for(command_name);
    if index < 0 {
        return slint::Image::default();
    }
    ICON_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(index)
            .or_insert_with(|| {
                #[cfg(test)]
                ICON_LOADS.with(|n| n.set(n.get() + 1));
                crate::icons::icon_image(&format!("icon{index:02}"))
            })
            .clone()
    })
}

thread_local! {
    /// Decoded command icons keyed by `ImageIndex` — the implementation of the
    /// `imgListCmd` `ImageList` (bounded: 36 slots, 16x16 px each).
    /// `slint::Image` clones share the same decoded buffer.
    static ICON_CACHE: RefCell<HashMap<i32, slint::Image>> = RefCell::new(HashMap::new());

    /// Test-only decode counter: icon decodes actually served by
    /// [`icon_for`] (cache misses only). The scale regression guard
    /// (w3-perf-scale F1 / T6) asserts a refresh over N rows decodes each
    /// `ImageIndex` at most once — the pre-cache code decoded per row.
    #[cfg(test)]
    static ICON_LOADS: std::cell::Cell<usize> = std::cell::Cell::new(0);
}

// ---------------------------------------------------------------------------
// `ListViewItem.IndentCount` side store
// ---------------------------------------------------------------------------
//
// C# keeps `IndentCount` as per-`ListViewItem` state, NOT derived from the
// command structure on every paint. `RedrawListViewIndent`
// is the only wholesale recompute and runs only
// from `BulkAddCommands`, `DeleteSelected`, `DeleteAt` and — for
// IF/REPEAT/END IF/END REPEAT only — `AddNewCommandToList`
//. `listCommands_DragDrop` clones carry the value
// with the item; `MoveSelected` re-`Insert`s the swapped neighbour as a
// NEW `ListViewItem` (`Items.Insert(i, val.Text, val.ImageIndex)` —
// `IndentCount` is not copied, so it resets to 0); in-place edits
// (`FormatListItem`) never touch it. Indents therefore go STALE after
// drag/move until the next structural op redraws from its index.
//
// The Slint row model is rebuilt from the command collection on every
// refresh, so the per-item values live here — a positional `Vec<i32>`
// parallel to `collection.commands()`, keyed by the collection's address
// (the document `AppState.collection` is never moved after startup).
// `edit_flow.rs` mirrors every `Items` mutation with the matching
// update; [`rows_from_collection`] validates the book by row count and
// member `Arc` sum and falls back to a structural recompute when they
// diverge (unhooked `collection_mut` writes, address reuse in tests).

/// Stored `IndentCount` values for one command list.
#[derive(Default)]
struct IndentBook {
    /// `ListViewItem.IndentCount` per row.
    indents: Vec<i32>,
    /// Order-insensitive member fingerprint: wrapping sum of the
    /// `SharedCommand` `Arc` addresses. Survives reorder/drag (same
    /// members) while catching membership changes from unhooked writes.
    members: u64,
}

thread_local! {
    static INDENT_BOOKS: RefCell<HashMap<usize, IndentBook>> = RefCell::new(HashMap::new());
}

fn book_key(collection: &MacroCommandsCollection) -> usize {
    collection as *const MacroCommandsCollection as usize
}

fn member_ptr(command: &SharedCommand) -> u64 {
    // `Arc::as_ptr` on `Arc<Mutex<dyn MacroCommand>>` is a WIDE pointer —
    // drop the metadata via a thin `*const u8` hop before taking the
    // address (identity only; the value is never dereferenced).
    Arc::as_ptr(command) as *const u8 as usize as u64
}

fn member_sum(commands: &[SharedCommand]) -> u64 {
    commands
        .iter()
        .fold(0u64, |acc, c| acc.wrapping_add(member_ptr(c)))
}

/// Flow-command classes for indent bookkeeping — mirrors the specified `is`
/// checks: `IfMacroCommand` (every IF* subclass), `RepeatCommand`,
/// `EndIfCommand`, `EndRepeatCommand`. `ElseCommand` is in NONE of them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// IF* / REPEAT — opens a level AFTER its own row.
    Open,
    /// END IF / END REPEAT — closes a level; the row gets the dedented value.
    Close,
    Plain,
}

fn flow_of(command: &SharedCommand) -> Flow {
    // `try_lock` like `rows_from_collection`: a poisoned mutex means the
    // command is mid-`process()` on the playback worker — treat it as
    // Plain rather than blocking the UI tick.
    let Ok(command) = command.try_lock() else {
        return Flow::Plain;
    };
    match command.kind() {
        CommandKind::If | CommandKind::Repeat => Flow::Open,
        CommandKind::EndIf | CommandKind::EndRepeat => Flow::Close,
        _ => Flow::Plain,
    }
}

/// `true` for the four types `AddNewCommandToList` treats as flow
/// commands (`IfMacroCommand | RepeatCommand | EndIfCommand |
/// EndRepeatCommand` — ELSE is excluded).
fn is_flow_boundary(flow: Flow) -> bool {
    matches!(flow, Flow::Open | Flow::Close)
}

/// Full structural recompute — what every row's `IndentCount` becomes when
/// the ListView is (re)built from scratch (`Items.Clear` +
/// `BulkAddCommands` → `RedrawListViewIndent(0)`).
fn structural_indents(collection: &MacroCommandsCollection) -> Vec<i32> {
    let mut indents = Vec::with_capacity(collection.len());
    let mut num = 0i32;
    for command in collection.commands() {
        match flow_of(command) {
            Flow::Open => {
                indents.push(num);
                num += 1;
            }
            Flow::Close => {
                num = (num - 1).max(0);
                indents.push(num);
            }
            Flow::Plain => indents.push(num),
        }
    }
    indents
}

/// Borrow the indent book for `collection`, creating it (structural) or
/// rebuilding it when it no longer describes this list. Validation is
/// row count + member sum — hooked mutations keep both in sync; anything
/// else (a direct `collection_mut` write, a recycled stack address in
/// tests) rebuilds, which is what a fresh ListView load produces anyway.
fn with_book<R>(collection: &MacroCommandsCollection, f: impl FnOnce(&mut IndentBook) -> R) -> R {
    let key = book_key(collection);
    let len = collection.len();
    let members = member_sum(collection.commands());
    INDENT_BOOKS.with(|books| {
        let mut books = books.borrow_mut();
        let book = books.entry(key).or_default();
        if book.indents.len() != len || book.members != members {
            *book = IndentBook {
                indents: structural_indents(collection),
                members,
            };
        }
        f(book)
    })
}

/// The stored `IndentCount` per row — stale values included (C# ListView
/// item state). Self-heals into a structural recompute when the book
/// doesn't describe this collection.
pub(crate) fn indent_snapshot(collection: &MacroCommandsCollection) -> Vec<i32> {
    with_book(collection, |book| book.indents.clone())
}

/// `Items.Insert`/`Add` of fresh `ListViewItem`s — `IndentCount`
/// defaults to 0. Call BEFORE the matching `collection.insert_at`/`add`:
/// the book is advanced to the post-insert shape (zeroed slots + member
/// sum) while the collection still shows the pre-insert state.
pub(crate) fn indent_note_insert(
    collection: &MacroCommandsCollection,
    at: usize,
    added: &[SharedCommand],
) {
    if added.is_empty() {
        return;
    }
    let sum = member_sum(added);
    let at = at.min(collection.len());
    with_book(collection, |book| {
        // One splice, not an insert per row — the per-row loop is
        // O(n) memmove each, quadratic on a large paste/import.
        let pos = at.min(book.indents.len());
        book.indents
            .splice(pos..pos, std::iter::repeat_n(0, added.len()));
        book.members = book.members.wrapping_add(sum);
    });
}

/// `Items.Remove`/`RemoveAt` — the item's stored `IndentCount` leaves
/// with it. Call BEFORE the matching collection removal.
pub(crate) fn indent_note_remove(
    collection: &MacroCommandsCollection,
    index: usize,
    removed: &SharedCommand,
) {
    with_book(collection, |book| {
        if index < book.indents.len() {
            book.indents.remove(index);
        }
        book.members = book.members.wrapping_sub(member_ptr(removed));
    });
}

/// Batched [`indent_note_remove`] — the `removed` slice must be the
/// commands leaving `start..start+removed.len()`.
pub(crate) fn indent_note_remove_range(
    collection: &MacroCommandsCollection,
    start: usize,
    removed: &[SharedCommand],
) {
    if removed.is_empty() {
        return;
    }
    let sum = member_sum(removed);
    with_book(collection, |book| {
        let end = start.saturating_add(removed.len()).min(book.indents.len());
        if start < end {
            book.indents.drain(start..end);
        }
        book.members = book.members.wrapping_sub(sum);
    });
}

/// Batched [`indent_note_remove`] for an arbitrary index set
/// (`DeleteSelected`): one book validation + one retain pass instead
/// of a full member-sum scan per deleted row. `indices` must be the
/// rows leaving, `removed` those commands (for the member sum).
pub(crate) fn indent_note_remove_indices(
    collection: &MacroCommandsCollection,
    indices: &[usize],
    removed: &[SharedCommand],
) {
    if indices.is_empty() {
        return;
    }
    let mut sorted: Vec<usize> = indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let sum = member_sum(removed);
    with_book(collection, |book| {
        let (mut pos, mut next) = (0usize, 0usize);
        book.indents.retain(|_| {
            let keep = sorted.get(next) != Some(&pos);
            if !keep {
                next += 1;
            }
            pos += 1;
            keep
        });
        book.members = book.members.wrapping_sub(sum);
    });
}

/// `Items.Clear()` — every `ListViewItem` (and its `IndentCount`) is
/// dropped; the next access rebuilds structurally like a fresh load.
pub(crate) fn indent_note_clear(collection: &MacroCommandsCollection) {
    let key = book_key(collection);
    INDENT_BOOKS.with(|books| books.borrow_mut().remove(&key));
}

/// `ListViewItem` swap that keeps the ROW's `IndentCount` — used by
/// `replace_command` (C# edits mutate the item in place; the Rust
/// remove+insert keeps the same position, so only the member fingerprint
/// changes).
pub(crate) fn indent_note_replace(
    collection: &MacroCommandsCollection,
    old: &SharedCommand,
    new: &SharedCommand,
) {
    with_book(collection, |book| {
        book.members = book
            .members
            .wrapping_sub(member_ptr(old))
            .wrapping_add(member_ptr(new));
    });
}

/// `listCommands_DragDrop`: each dragged item is re-inserted as a
/// `Clone()` then the specified behaviour removed — `Clone()` carries `IndentCount`,
/// so the stored value TRAVELS with the row. Call BEFORE the collection's
/// remove/insert pair (`from`/`to` in the same coordinates the collection
/// ops use: `to` is the post-removal insert index).
pub(crate) fn indent_note_move(collection: &MacroCommandsCollection, from: usize, to: usize) {
    with_book(collection, |book| {
        if from >= book.indents.len() {
            return;
        }
        let value = book.indents.remove(from);
        let pos = to.min(book.indents.len());
        book.indents.insert(pos, value);
    });
}

/// Undo/redo of a reorder: several rows change places at once.
/// Each `(from, to)` pair's stored `IndentCount` travels with its
/// row — values are extracted at the `from` positions first, then
/// inserted at the `to` positions ascending, mirroring the
/// extract-then-insert the collection undergoes. Membership and
/// length are unchanged, so the book stays valid throughout.
pub(crate) fn indent_note_move_many(
    collection: &MacroCommandsCollection,
    moves: &[(usize, usize)],
) {
    with_book(collection, |book| {
        let mut extracted: Vec<(usize, i32)> = moves
            .iter()
            .filter_map(|&(from, to)| book.indents.get(from).map(|&v| (to, v)))
            .collect();
        let mut froms: Vec<usize> = moves.iter().map(|&(from, _)| from).collect();
        froms.sort_unstable();
        froms.dedup();
        let mut pos = 0usize;
        let mut next = 0usize;
        book.indents.retain(|_| {
            let keep = froms.get(next) != Some(&pos);
            if !keep {
                next += 1;
            }
            pos += 1;
            keep
        });
        extracted.sort_by_key(|&(to, _)| to);
        for (to, value) in extracted {
            let at = to.min(book.indents.len());
            book.indents.insert(at, value);
        }
    });
}

/// `MoveSelected`: the swapped neighbour is re-inserted via
/// `Items.Insert(i, val.Text, val.ImageIndex)` — a NEW `ListViewItem`
/// whose `IndentCount` defaults to 0 (the specified copies ForeColor/SubItems/
/// Tag but NOT IndentCount). Call BEFORE the collection remove/insert.
pub(crate) fn indent_note_move_selected(
    collection: &MacroCommandsCollection,
    boundary: usize,
    insert_at: usize,
) {
    with_book(collection, |book| {
        if boundary < book.indents.len() {
            book.indents.remove(boundary);
        }
        let pos = insert_at.min(book.indents.len());
        book.indents.insert(pos, 0);
    });
}

/// Restore recorded stored indents at explicit positions — undo/redo
/// of a reorder puts back the exact pre/post-move values (a swapped
/// neighbour's indent was reset by the move itself, so letting values
/// merely travel with their rows would lose the original). Call
/// AFTER the collection reorder; membership is unchanged, so the
/// book stays valid.
pub(crate) fn indent_note_set_many(collection: &MacroCommandsCollection, values: &[(usize, i32)]) {
    if values.is_empty() {
        return;
    }
    with_book(collection, |book| {
        for &(index, value) in values {
            if let Some(slot) = book.indents.get_mut(index) {
                *slot = value;
            }
        }
    });
}

/// `RedrawListViewIndent(startFrom)`: recompute
/// stored indents from `start_from` to the end, seeded by the STORED
/// (possibly stale) indent of `start_from - 1`. Early-returns when
/// `start_from >= count`, like the specified.
pub(crate) fn indent_redraw_from(collection: &MacroCommandsCollection, start_from: usize) {
    with_book(collection, |book| {
        if start_from >= book.indents.len() {
            return;
        }
        let mut num = if start_from == 0 {
            0
        } else {
            book.indents[start_from - 1].max(0)
        };
        for i in start_from..book.indents.len() {
            match collection
                .commands()
                .get(i)
                .map(flow_of)
                .unwrap_or(Flow::Plain)
            {
                Flow::Open => {
                    book.indents[i] = num;
                    num += 1;
                }
                Flow::Close => {
                    num = (num - 1).max(0);
                    book.indents[i] = num;
                }
                Flow::Plain => book.indents[i] = num,
            }
        }
    });
}

/// `AddNewCommandToList` tail: after the edit
/// dialog resolves OK, the inserted row's `IndentCount` is set from the
/// PREVIOUS item's stored value (+1 when that item is IF/REPEAT/END IF/
/// END REPEAT), and — only when the NEW command is one of those four
/// types — `RedrawListViewIndent` runs from the insert index.
///
/// `num` is the specified insert index (`-1` = appended with no focused item);
/// `live_pos` is the inserted command's CURRENT index (`val.Index` — the
/// C# sets `IndentCount` on the item object, so a record merge that moved
/// the row still lands on it; `None` = the item already left the list,
/// where the specified write is a no-op but the redraw still runs).
pub(crate) fn indent_apply_insert_rule(
    collection: &MacroCommandsCollection,
    num: i64,
    live_pos: Option<usize>,
    new_is_flow: bool,
) {
    with_book(collection, |book| {
        if let Some(pos) = live_pos {
            if pos < book.indents.len() {
                book.indents[pos] = if num < 1 {
                    // `num < 1` -> IndentCount = 0 (append with
                    // FocusedItem == null).
                    0
                } else {
                    let prev = (num - 1) as usize;
                    let prev_indent = book.indents.get(prev).copied().unwrap_or(0).max(0);
                    let prev_flow = collection
                        .commands()
                        .get(prev)
                        .map(flow_of)
                        .map(is_flow_boundary)
                        .unwrap_or(false);
                    prev_indent + i32::from(prev_flow)
                };
            }
        }
    });
    if new_is_flow {
        let start = if num == -1 { 0 } else { num.max(0) as usize };
        indent_redraw_from(collection, start);
    }
}

/// Detail-column text as a single line. Several commands carry
/// genuinely multi-line payloads in `describe()` (a MESSAGE BOX /
/// TYPE TEXT body stored with CRLF, a file path or window title
/// containing a tab), but a list row is one fixed-height line: the
/// Slint `Text` has no vertical clip, so a raw newline paints its
/// second line over the row below, and other control characters
/// render as boxes (or truncate the accessible description at a
/// NUL). Flatten each control character to a space — a CRLF pair
/// counts as one line break, hence one space — so word separation
/// survives. The Unicode line/paragraph separators (U+2028/U+2029)
/// flatten the same way: they are not control characters, but they
/// are mandatory line breaks, so a TYPE TEXT payload carrying one
/// (pasted from a web page or PDF, or loaded from a macro file)
/// painted its tail over the row below exactly like a raw newline
/// — and Find already reads them as the space the row should show.
/// Invisible format chars escape as `\u{...}` instead of passing
/// through: the list is where a user inspects a shared macro
/// before playing it, and a bidi override in a detail column
/// visually reorders the payload (a path or text reads as a
/// different name than it carries) while a zero-width char hides
/// inside it — the same spoofing the launcher row, Recent labels,
/// window title and notices already escape, via the shared
/// classification. A ZWJ/ZWNJ in joining context (emoji sequence,
/// complex-script word), a well-formed flag tag sequence, and
/// ordinary RTL letters render as written. Everything else (long
/// text, wide/combining unicode) passes through untouched;
/// horizontal clipping is the list's `overflow: clip`, exactly
/// like a single-line list item.
pub(crate) fn single_line_detail(text: String) -> SharedString {
    use openrecorder_engine::display_text::{escapes_in_context, flag_tag_keep_mask};
    let flattens = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    // Fast path: nothing to flatten or escape (the common row).
    // The scan judges escapes with their original neighbours, so
    // a joining ZWJ or script-context blank does not force a
    // rebuild that would only reproduce the text.
    {
        let mut chars = text.chars().peekable();
        let mut prev = None;
        let mut clean = true;
        while let Some(c) = chars.next() {
            if flattens(c) || escapes_in_context(c, prev, chars.peek().copied(), true) {
                clean = false;
                break;
            }
            prev = Some(c);
        }
        if clean {
            return text.into();
        }
    }
    // Tag chars escape unless they form a subdivision-flag
    // sequence; that judgement needs the collected chars, but
    // only when a flag base is present at all.
    let keep_tag = if text.contains('\u{1f3f4}') {
        let chars: Vec<char> = text.chars().collect();
        flag_tag_keep_mask(&chars)
    } else {
        Vec::new()
    };
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut prev = None;
    let mut index = 0usize;
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
            index += 1;
            out.push(' ');
            prev = Some('\n');
        } else if flattens(c) {
            out.push(' ');
            prev = Some(c);
        } else if keep_tag.get(index).copied().unwrap_or(false) {
            out.push(c);
            prev = Some(c);
        } else if escapes_in_context(c, prev, chars.peek().copied(), true) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
            prev = Some(c);
        } else {
            out.push(c);
            prev = Some(c);
        }
        index += 1;
    }
    out.into()
}

/// Port of `MainForm.RefreshGrid`: one [`CommandRow`] per command with the
/// stored IF/REPEAT indent level (`ListViewItem.IndentCount` — stale
/// values included), describe split and colors resolved. `selected`
/// starts false — apply [`apply_selection`] afterwards.
pub fn rows_from_collection(collection: &MacroCommandsCollection) -> Vec<CommandRow> {
    let indents = indent_snapshot(collection);
    let mut rows = Vec::with_capacity(collection.len());
    for (i, shared) in collection.commands().iter().enumerate() {
        let indent = indents.get(i).copied().unwrap_or(0);
        // A poisoned mutex means the command is being edited elsewhere; the
        // C# has no equivalent (single-threaded UI). Skip the row's dynamic
        // fields but keep a placeholder so indices stay aligned.
        // `try_lock`, not `lock`: the playback worker holds the CURRENT
        // command's mutex for the whole `process()` call — including
        // DELAY/WAIT sleeps — so a blocking `lock()` here froze the UI
        // tick for the entire delay (PlaybackForm never appeared).
        let command = match shared.try_lock() {
            Ok(command) => command,
            Err(_) => {
                rows.push(CommandRow {
                    name: SharedString::default(),
                    col2: SharedString::default(),
                    col3: SharedString::default(),
                    col4: SharedString::default(),
                    icon: slint::Image::default(),
                    color: item_color_slint(ItemColor::Red),
                    detail_color: DETAIL_BLACK,
                    indent,
                    selected: false,
                });
                continue;
            }
        };

        let describe = command.describe();
        let item_color = command.item_color();
        let name_color = item_color_slint(item_color);
        // Reference-verified: the desktop UI ListView subitems inherit the item's
        // ForeColor — red commands show ALL columns red, not just the
        // name (the Mouse/Keyboard/Delay explicit SubItems[x].ForeColor
        // sets use the same colour as the item, so they change nothing).
        let detail_color = name_color;

        rows.push(CommandRow {
            name: SharedString::from(command.command_name()),
            col2: single_line_detail(describe.get(1).cloned().unwrap_or_default()),
            col3: single_line_detail(describe.get(2).cloned().unwrap_or_default()),
            col4: single_line_detail(describe.get(3).cloned().unwrap_or_default()),
            icon: icon_for(command.command_name()),
            color: name_color,
            detail_color,
            indent,
            selected: false,
        });
    }
    rows
}

/// Indices of the rows currently flagged `selected`, ascending.
pub fn selected_indices(rows: &[CommandRow]) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, r)| r.selected)
        .map(|(i, _)| i)
        .collect()
}

/// Rewrite the `selected` flags from an index set (out-of-range ignored).
pub fn apply_selection(rows: &mut [CommandRow], indices: &[usize]) {
    for row in rows.iter_mut() {
        row.selected = false;
    }
    for &i in indices {
        if let Some(row) = rows.get_mut(i) {
            row.selected = true;
        }
    }
}

/// the desktop UI ListView click semantics for `selection-changed`:
/// - plain click: select only `index`, anchor := index
/// - Ctrl+click: toggle `index`, anchor := index
/// - Shift+click: select the anchor..=index range (anchor unchanged)
/// - Ctrl+Shift+click: add the anchor..=index range to the current
///   selection (anchor unchanged); a stale anchor falls back to the
///   Ctrl toggle, and rows past `count` never ride along
///
/// Returns `(new_selection_sorted, new_anchor)`. `anchor` is the index the
/// last plain/Ctrl click landed on (the desktop UI `AnchorIndex`-ish).
pub fn click_selection(
    current: &[usize],
    index: usize,
    control: bool,
    shift: bool,
    anchor: usize,
    count: usize,
) -> (Vec<usize>, usize) {
    if index >= count {
        // The clicked row no longer exists (the list shrank under a
        // queued click, or is empty): the click itself is ignored,
        // but the selection must still be sanitised like every
        // other branch — returning `current` verbatim let stale
        // rows past `count` (and duplicates) ride along as phantom
        // selected indices no row displays, inflating the selected
        // count Edit/Delete/Play-from-cursor then act on.
        let mut selection: Vec<usize> =
            current.iter().copied().filter(|&i| i < count).collect();
        selection.sort_unstable();
        selection.dedup();
        return (selection, anchor);
    }
    if shift && anchor < count {
        let (lo, hi) = if anchor <= index {
            (anchor, index)
        } else {
            (index, anchor)
        };
        let mut selection: Vec<usize> = (lo..=hi).collect();
        if control {
            // Ctrl+Shift adds the range to the existing selection
            // instead of replacing it, so rows picked with earlier
            // Ctrl+clicks survive. Rows past `count` are stale (the
            // list shrank under the selection) and must not ride
            // along as phantom selected indices.
            selection.extend(current.iter().copied().filter(|&i| i < count));
            selection.sort_unstable();
            selection.dedup();
        }
        return (selection, anchor);
    }
    let mut selection: Vec<usize> = if control {
        // Drop stale rows past `count` for the same reason as above.
        let mut s: Vec<usize> = current.iter().copied().filter(|&i| i < count).collect();
        match s.iter().position(|&i| i == index) {
            Some(pos) => {
                s.remove(pos);
                s
            }
            None => {
                s.push(index);
                s.sort_unstable();
                s
            }
        }
    } else {
        vec![index]
    };
    selection.sort_unstable();
    selection.dedup();
    (selection, index)
}

/// ListView marquee (selection-rectangle) semantics for a drag
/// starting in the empty client area: the rows intersecting the
/// rectangle (`first..=last`, `-1/-1` when it intersects none) become
/// the selection; with Ctrl or Shift held (`additive`, sampled live
/// during the drag by the Slint side) they are ADDED to the
/// pre-drag `base` selection instead of replacing it. Treating
/// Shift exactly like Ctrl (union, never
/// toggle or anchor-range) is a deliberate approximation: it keeps
/// both modifier drags predictable and matches the empty-area click
/// rule that either modifier preserves the selection, but it is not
/// pinned against a reference control. The transition is recomputed
/// from `base` on every rectangle change, so shrinking the rectangle
/// deselects rows it no longer covers (plain) while `base` rows stay
/// selected (additive). Returns the new sorted selection. Bounds are
/// intersected with `0..count`: a rectangle wholly past either end
/// selects nothing rather than clamping onto the nearest row.
pub fn marquee_selection(
    base: &[usize],
    first: i32,
    last: i32,
    additive: bool,
    count: usize,
) -> Vec<usize> {
    let mut selection: Vec<usize> = if additive {
        base.iter().copied().filter(|&i| i < count).collect()
    } else {
        Vec::new()
    };
    if count > 0 && last >= 0 && last >= first {
        let lo = first.max(0) as usize;
        if lo < count {
            let hi = (last as usize).min(count - 1);
            if hi >= lo {
                selection.extend(lo..=hi);
            }
        }
    }
    selection.sort_unstable();
    selection.dedup();
    selection
}

/// Row pitch of the command list (mirrors `row-h` in
/// command_list.slint).
pub const COMMAND_ROW_H: f32 = 17.0;

/// Whether the shell tick may consume queued reveal candidates
/// (reorder / removal / explicit `EnsureVisible`) this tick: the
/// list must be presented — window shown, not minimised, not
/// hidden for recording/playback — with a laid-out viewport.
/// Consuming them on a hidden/minimised tick discarded the
/// reveal (or let the list apply it against stale geometry), so
/// restoring left the selection outside the viewport with
/// nothing queued; deferring keeps the candidates for the first
/// presented tick, where they are judged against the live
/// scroll offset and consumed exactly once. A modal dialog over
/// a presented window does not defer: the geometry is valid and
/// scrolling behind the dialog is harmless.
pub fn reveal_tick_presented(list_visible: bool, viewport_h: f32) -> bool {
    list_visible && viewport_h > 0.5
}

/// Row index a viewport SHRINK should reveal, or `None` to leave
/// the scroll position alone. Shrinking the main window keeps the
/// scroll offset, so a selected/focused row near the viewport
/// bottom is cut off and Edit/Delete/Play-from-cursor then act on
/// a row the user cannot see. Reveal only when the shrink itself
/// hid the row: it was (at least partly) visible at `old_h` and
/// is no longer fully visible at `new_h`, given the current
/// `scroll_y`. A row the user had already scrolled away from
/// (wheel, scrollbar, marquee auto-scroll) stays put — resizing
/// must not fight a manual scroll — and a row that stays fully
/// visible needs no scroll at all.
///
/// Every selected row and the focused row (`current`, the
/// keyboard/Space target) are candidates: examining only the
/// selection head and `current` let a visible head/focus mask a
/// selected row the shrink had clipped — a non-contiguous
/// selection whose last Ctrl+click landed on the visible row, a
/// Shift+Up range whose focus sits at its visible top end, or a
/// Select All (which leaves `current` unset) viewed from its
/// bottom rows. The bottommost candidate the shrink actually
/// hid wins: the reveal is the list's minimum-scroll
/// `scroll-request`, so pinning that row to the viewport bottom
/// keeps every clipped candidate above it visible too, and it
/// stays pinned for the rest of a drag-shrink. A span taller
/// than the viewport only reveals rows that were visible before
/// the shrink — rows already below the viewport are never
/// yanked into view.
pub fn resize_reveal_target(
    selection: &[usize],
    current: Option<usize>,
    old_h: f32,
    new_h: f32,
    scroll_y: f32,
) -> Option<usize> {
    // Sub-pixel height jitter is not a shrink (the shell tick
    // keeps its baseline then, so a slow drag still accumulates
    // past this).
    if !(new_h < old_h - 0.5) {
        return None;
    }
    let hid = |row: usize| {
        let row_top = row as f32 * COMMAND_ROW_H;
        let row_bottom = row_top + COMMAND_ROW_H;
        let was_visible = row_bottom > scroll_y + 0.5 && row_top < scroll_y + old_h - 0.5;
        let now_clipped = row_bottom > scroll_y + new_h + 0.5;
        was_visible && now_clipped
    };
    selection
        .iter()
        .copied()
        .chain(current)
        .filter(|&row| hid(row))
        .max()
}

/// Row a stranded viewport should reveal to clamp back to the
/// content bottom, or `None` when the scroll offset is in range.
/// The Flickable does not clamp its content offset when the
/// content shrinks, so loading a shorter macro (or New, or
/// deleting through the end) while scrolled deep leaves the
/// viewport past the last row, showing blank space. Revealing
/// the first row at/past the maximum scroll offset with the
/// minimum-scroll `scroll-request` clamps the offset to that
/// maximum. Manual scrolling cannot pass the maximum, so the
/// clamp never fights the user. An empty list has no row to
/// reveal (the next insert queues its own reveal), and an
/// unlaid-out viewport (non-positive/NaN height) never clamps.
pub fn stranded_clamp_target(row_count: usize, viewport_h: f32, scroll_y: f32) -> Option<usize> {
    if row_count == 0 || !(viewport_h > 0.5) {
        return None;
    }
    let max_scroll = (row_count as f32 * COMMAND_ROW_H - viewport_h).max(0.0);
    (scroll_y > max_scroll + 0.5)
        .then(|| ((max_scroll / COMMAND_ROW_H).ceil() as usize).min(row_count - 1))
}

/// Row a row REMOVAL should reveal, or `None` to leave the scroll
/// position alone. Removing rows shifts every surviving row
/// below them up while the scroll offset stays put, so a
/// surviving selected/focused row near the viewport top can
/// slide above it — Edit/Delete/Play-from-cursor then act on a
/// row the user cannot see. (Direct delete/cut select the
/// neighbour and queue its reveal unconditionally; this covers
/// the removal-only undo/redo paths, where part of the selection
/// survives and no reveal was queued.) Reveal only when the
/// removal itself hid the row: it shifted up (a removed row sat
/// at/above it), was (at least partly) visible before, and is
/// clipped at the viewport top after. A row the user had
/// already scrolled away from — or had left partly clipped at
/// the top, with the removal only taking rows below it — stays
/// put: undo/redo must not fight a manual scroll. Every
/// selected row and the focused row are candidates (a visible
/// head must not mask a hidden focus, or vice versa); the
/// topmost hidden one wins, since the minimum-scroll reveal
/// top-aligns it and brings the rest back below it.
/// `removed_positions` are the pre-removal indices actually
/// removed, ascending. Failing a hidden candidate, a viewport
/// stranded past the shrunken content clamps via
/// [`stranded_clamp_target`].
pub fn removal_reveal_target(
    selection: &[usize],
    current: Option<usize>,
    removed_positions: &[usize],
    row_count: usize,
    scroll_y: f32,
    viewport_h: f32,
) -> Option<usize> {
    if row_count == 0 || !(viewport_h > 0.5) {
        return None;
    }
    if !removed_positions.is_empty() {
        let hid = |row: usize| {
            // A stale candidate past the shrunken list is not a
            // row that can be revealed; returning it would also
            // suppress the stranded-viewport clamp below.
            if row >= row_count {
                return false;
            }
            // The candidate's pre-removal index: each removed row
            // at/above it pushed it one row up.
            let mut before = row;
            for &pos in removed_positions {
                if pos <= before {
                    before += 1;
                }
            }
            let before_top = before as f32 * COMMAND_ROW_H;
            let was_visible = before_top + COMMAND_ROW_H > scroll_y + 0.5
                && before_top < scroll_y + viewport_h - 0.5;
            let now_clipped_top = row as f32 * COMMAND_ROW_H < scroll_y - 0.5;
            // `before > row`: the removal actually shifted this
            // row up. Without it, a row already partly clipped at
            // the top would be revealed by a removal that only
            // took rows below it.
            before > row && was_visible && now_clipped_top
        };
        if let Some(row) = selection
            .iter()
            .copied()
            .chain(current)
            .filter(|&row| hid(row))
            .min()
        {
            return Some(row);
        }
    }
    stranded_clamp_target(row_count, viewport_h, scroll_y)
}

/// Row a reorder should reveal, or `None` to leave the scroll
/// position alone. Move up/down queued no reveal, so a block
/// moved past the viewport edge left the selection clipped
/// (and repeated moves walked it further out of sight);
/// undoing a drag (or redoing one) likewise re-selected the
/// moved rows at their restored indices, so rows dragged
/// across a long macro jumped back outside the viewport on
/// Ctrl+Z while Edit/Delete/Play-from-cursor acted on them
/// invisibly (and symmetrically below it on redo). Reveal
/// only when the reorder itself hid the row: it actually
/// moved, was (at least partly) visible before, and is
/// clipped at either viewport edge after. A row the user had
/// already scrolled away from stays put — a reorder must not
/// fight a manual scroll — and a row that stays visible needs
/// no scroll. `candidates` are `(before, after)` index pairs
/// for every selected row plus the anchor and focused rows
/// (the caller resolves them by identity, composing rapid
/// reorders between shell ticks against the order before the
/// first of them); `priority` is the anchor's after-index
/// (falling back to the focus; after a reorder undo/redo the
/// anchor, focus and selection head coincide). The priority
/// row wins when the reorder hid it. Failing that, the
/// topmost row hidden above / bottommost hidden below wins —
/// minimum scroll then brings the rest of that side back —
/// but only when revealing it does not scroll a currently
/// visible priority row out of view: a selection can span
/// taller than the viewport (or scatter wider, when
/// non-contiguous), and keeping the anchor visible outranks
/// showing a stray selected row.
pub fn reorder_reveal_target(
    candidates: &[(usize, usize)],
    priority: Option<usize>,
    row_count: usize,
    scroll_y: f32,
    viewport_h: f32,
) -> Option<usize> {
    if row_count == 0 || !(viewport_h > 0.5) {
        return None;
    }
    // A stale priority/candidate past the current list cannot be
    // revealed; letting it win (or count as visible) would
    // suppress the reveal of a real row the reorder hid, and the
    // recorded candidates are consumed either way.
    let priority = priority.filter(|&row| row < row_count);
    let top = |row: usize| row as f32 * COMMAND_ROW_H;
    let visible_at = |row: usize| {
        top(row) + COMMAND_ROW_H > scroll_y + 0.5 && top(row) < scroll_y + viewport_h - 0.5
    };
    let clipped_above = |after: usize| top(after) < scroll_y - 0.5;
    let clipped_below = |after: usize| top(after) + COMMAND_ROW_H > scroll_y + viewport_h + 0.5;
    let hid = |&(before, after): &(usize, usize)| {
        after < row_count
            && before != after
            && visible_at(before)
            && (clipped_above(after) || clipped_below(after))
    };
    // The priority row the reorder hid: reveal it outright.
    if let Some(priority) = priority {
        if candidates
            .iter()
            .any(|&pair| pair.1 == priority && hid(&pair))
        {
            return Some(priority);
        }
    }
    // Scroll offset the minimum-scroll reveal of `after` would
    // land on, mirroring the list's `scroll-request` handler
    // (top-align a row above, bottom-align a row below, clamped
    // to the content) — used to keep a visible priority row
    // visible.
    let max_scroll = (row_count as f32 * COMMAND_ROW_H - viewport_h).max(0.0);
    let keeps_priority_visible = |after: usize| {
        let Some(priority) = priority else {
            return true;
        };
        if !visible_at(priority) {
            // Priority already off-screen (scrolled away from,
            // or it did not move): revealing a row the reorder
            // hid cannot hide it further, and a scrolled-away
            // anchor must not mask that row. A priority row left
            // partly clipped at an edge still counts as visible.
            return true;
        }
        let new_scroll = if clipped_above(after) {
            top(after).min(max_scroll)
        } else {
            (top(after) + COMMAND_ROW_H - viewport_h).clamp(0.0, max_scroll)
        };
        top(priority) >= new_scroll - 0.5
            && top(priority) + COMMAND_ROW_H <= new_scroll + viewport_h + 0.5
    };
    let hidden = candidates.iter().copied().filter(hid);
    hidden
        .clone()
        .filter(|&(_, after)| clipped_above(after) && keeps_priority_visible(after))
        .map(|(_, after)| after)
        .min()
        .or_else(|| {
            hidden
                .filter(|&(_, after)| clipped_below(after) && keeps_priority_visible(after))
                .map(|(_, after)| after)
                .max()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::collection::MacroCommandsCollection;
    use openrecorder_engine::commands::flow::{
        CommentCommand, ElseCommand, EndIfCommand, EndRepeatCommand,
    };
    use openrecorder_engine::commands::input::{
        DelayCommand, KeyboardCommand, MouseCommand, TypeTextCommand,
    };
    use openrecorder_engine::commands::misc::MessageBoxCommand;
    use openrecorder_engine::commands_if::IfMessageCommand;
    use openrecorder_engine::commands_wait::{RepeatCommand, WaitForCursorCommand};
    use openrecorder_engine::primitives::{KeyboardEventType, MouseEventCodes};
    use std::sync::{Arc, Mutex};

    /// Command with no icon mapping (`_ => -1`).
    struct Stub;
    impl openrecorder_engine::command::MacroCommand for Stub {
        fn process(
            &mut self,
            _ctx: &mut openrecorder_engine::command::CommandContext,
        ) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "STUB"
        }
        fn to_line(&self) -> String {
            "STUB".to_string()
        }
    }

    fn add<C: openrecorder_engine::command::MacroCommand + 'static>(
        coll: &mut MacroCommandsCollection,
        cmd: C,
    ) {
        coll.add(Arc::new(Mutex::new(cmd)));
    }

    fn delay(ms: i32) -> DelayCommand {
        DelayCommand {
            pause_in_milliseconds: ms,
            randomize: false,
            randomize_milliseconds: 0,
        }
    }

    #[test]
    fn colors_match_csharp_list_item_color() {
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, delay(100)); // Delay -> Gray
        add(&mut coll, MouseCommand::default()); // Mouse -> Green
        add(&mut coll, KeyboardCommand::default()); // Keyboard -> Blue
        add(&mut coll, CommentCommand { text: "x".into() }); // other -> Red
        add(&mut coll, WaitForCursorCommand::new()); // engine: Red (no C# override)
        add(
            &mut coll,
            MessageBoxCommand {
                message_text: "t".into(),
            },
        ); // Red

        let rows = rows_from_collection(&coll);
        assert_eq!(rows[0].color, GRAY_TEXT);
        assert_eq!(rows[1].color, GREEN_TXT);
        assert_eq!(rows[2].color, BLUE_TXT);
        assert_eq!(rows[3].color, RED_TXT);
        assert_eq!(rows[4].color, RED_TXT);
        assert_eq!(rows[5].color, RED_TXT);
    }

    #[test]
    fn detail_columns_inherit_row_color() {
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, delay(5));
        add(&mut coll, KeyboardCommand::default());
        add(&mut coll, CommentCommand { text: "x".into() });

        let rows = rows_from_collection(&coll);
        // Reference-verified: the desktop UI subitems inherit item ForeColor, so
        // every detail column takes the row color — including red rows.
        assert_eq!(rows[0].detail_color, GRAY_TEXT);
        assert_eq!(rows[1].detail_color, BLUE_TXT);
        assert_eq!(rows[2].detail_color, RED_TXT);
    }

    #[test]
    fn indent_tracks_if_repeat_nesting() {
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, CommentCommand { text: "a".into() });
        add(&mut coll, RepeatCommand::new());
        add(&mut coll, CommentCommand { text: "b".into() });
        add(&mut coll, RepeatCommand::new());
        add(&mut coll, CommentCommand { text: "c".into() });
        add(&mut coll, EndRepeatCommand);
        add(&mut coll, CommentCommand { text: "d".into() });
        add(&mut coll, EndRepeatCommand);
        add(&mut coll, CommentCommand { text: "e".into() });

        let rows = rows_from_collection(&coll);
        let indents: Vec<i32> = rows.iter().map(|r| r.indent).collect();
        // REPEAT opens AFTER its row; END REPEAT dedents to the opener's level.
        assert_eq!(indents, vec![0, 0, 1, 1, 2, 1, 1, 0, 0]);
    }

    #[test]
    fn indent_endif_dedents_and_clamps_at_zero() {
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, EndIfCommand); // unbalanced: clamps at 0
        add(
            &mut coll,
            IfMessageCommand {
                message_text: "q".into(),
            },
        );
        add(&mut coll, ElseCommand);
        add(&mut coll, EndIfCommand);
        add(&mut coll, CommentCommand { text: "z".into() });

        let rows = rows_from_collection(&coll);
        let indents: Vec<i32> = rows.iter().map(|r| r.indent).collect();
        // ELSE does not change depth; END IF aligns with its IF (level 0).
        assert_eq!(indents, vec![0, 0, 1, 0, 0]);
    }

    fn indents_of(coll: &MacroCommandsCollection) -> Vec<i32> {
        rows_from_collection(coll)
            .iter()
            .map(|r| r.indent)
            .collect()
    }

    #[test]
    fn indent_drag_carries_indent_with_row() {
        // w2 F1 (STALE at audit HEAD): `listCommands_DragDrop`
        // re-inserts a `Clone()` of the dragged item, and `Clone()`
        // carries `IndentCount` — the stored indent TRAVELS with the
        // row; no `RedrawListViewIndent` runs. A structural recompute
        // would show 0 for the moved row.
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            IfMessageCommand {
                message_text: "q".into(),
            },
        );
        add(&mut coll, delay(100));
        add(&mut coll, EndIfCommand);
        assert_eq!(indents_of(&coll), vec![0, 1, 0]);

        // Drag DELAY (index 1) to after END IF (post-removal index 2),
        // mirroring `reorder_drag`: note first, then remove + insert.
        let dragged = coll.get(1).cloned().unwrap();
        indent_note_move(&coll, 1, 2);
        coll.remove_at(1);
        coll.insert_at(2, dragged);
        // Structural indents for [IF, END IF, DELAY] would be [0, 0, 0];
        // the dragged row keeps its stored 1 like the specified clone.
        assert_eq!(indents_of(&coll), vec![0, 0, 1]);
    }

    #[test]
    fn indent_move_selected_resets_neighbour_to_zero() {
        // w2 F1 (STALE at audit HEAD): `MoveSelected` re-`Insert`s
        // the swapped neighbour as a NEW `ListViewItem` — `IndentCount`
        // defaults to 0 (never copied) — and never calls
        // `RedrawListViewIndent`, so every other stored indent stays
        // put (stale).
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            IfMessageCommand {
                message_text: "q".into(),
            },
        );
        add(&mut coll, delay(100));
        add(&mut coll, EndIfCommand);
        add(&mut coll, CommentCommand { text: "z".into() });
        assert_eq!(indents_of(&coll), vec![0, 1, 0, 0]);

        // Move DELAY (index 1) down one: the neighbour END IF (index 2)
        // is re-inserted at index 1 with indent 0, mirroring
        // `move_selected` (delta +1: boundary 2, insert_at 1).
        let neighbour = coll.get(2).cloned().unwrap();
        indent_note_move_selected(&coll, 2, 1);
        coll.remove_at(2);
        coll.insert_at(1, neighbour);
        // [IF, END IF, DELAY, COMMENT]: structural would be [0, 0, 0, 0];
        // the re-inserted neighbour shows 0 while DELAY keeps its stale 1.
        assert_eq!(indents_of(&coll), vec![0, 0, 1, 0]);
    }

    #[test]
    fn indent_plain_insert_keeps_followers_stale() {
        // w2 F1 (STALE at audit HEAD): `AddNewCommandToList` sets the
        // inserted row's `IndentCount` from the PREVIOUS item's stored
        // value (+1 when that item is IF/REPEAT/END IF/END REPEAT) and
        // only runs `RedrawListViewIndent` when the NEW command is a
        // flow type — a plain insert leaves followers (and their stale
        // indents) alone.
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            IfMessageCommand {
                message_text: "q".into(),
            },
        );
        add(&mut coll, delay(100));
        add(&mut coll, EndIfCommand);
        // First make DELAY stale: drag it past END IF (keeps indent 1).
        let dragged = coll.get(1).cloned().unwrap();
        indent_note_move(&coll, 1, 2);
        coll.remove_at(1);
        coll.insert_at(2, dragged);
        assert_eq!(indents_of(&coll), vec![0, 0, 1]);

        // Insert a plain COMMENT after IF (num = 1): fresh item, then
        // the insert rule gives it prev(0) + 1 (prev is IF); no redraw.
        let comment: SharedCommand = Arc::new(Mutex::new(CommentCommand { text: "n".into() }));
        indent_note_insert(&coll, 1, std::slice::from_ref(&comment));
        coll.insert_at(1, comment);
        indent_apply_insert_rule(&coll, 1, Some(1), false);
        // [IF, COMMENT, END IF, DELAY]: structural would be [0, 1, 0, 0];
        // DELAY keeps its stale 1.
        assert_eq!(indents_of(&coll), vec![0, 1, 0, 1]);
    }

    #[test]
    fn indent_flow_insert_redraws_from_insert_index() {
        // Same stale setup as `indent_plain_insert_keeps_followers_stale`,
        // but the new command is a flow type, so `RedrawListViewIndent(num)`
        // runs and heals the stale tail.
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            IfMessageCommand {
                message_text: "q".into(),
            },
        );
        add(&mut coll, delay(100));
        add(&mut coll, EndIfCommand);
        let dragged = coll.get(1).cloned().unwrap();
        indent_note_move(&coll, 1, 2);
        coll.remove_at(1);
        coll.insert_at(2, dragged);
        assert_eq!(indents_of(&coll), vec![0, 0, 1]);

        // Insert END IF after IF (num = 1): the rule sets it to
        // prev(0) + 1, then the flow-type redraw from 1 recomputes the
        // tail from the stored indent of row 0.
        let endif: SharedCommand = Arc::new(Mutex::new(EndIfCommand));
        indent_note_insert(&coll, 1, std::slice::from_ref(&endif));
        coll.insert_at(1, endif);
        indent_apply_insert_rule(&coll, 1, Some(1), true);
        assert_eq!(indents_of(&coll), vec![0, 0, 0, 0]);
    }

    #[test]
    fn describe_parts_fill_columns_2_to_4() {
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            KeyboardCommand {
                key_code: 65,
                key_event_type: KeyboardEventType::KeyPress,
            },
        );
        add(&mut coll, delay(250));
        add(
            &mut coll,
            CommentCommand {
                text: "note".into(),
            },
        );

        let rows = rows_from_collection(&coll);
        // describe() = ["KEYBOARD", type, "\"A\"", ""] -> cols 2..4.
        assert_eq!(rows[0].name, "KEYBOARD");
        assert_eq!(rows[0].col2, "KeyPress");
        assert_eq!(rows[0].col3, "\"A\"");
        assert_eq!(rows[0].col4, "");
        // DELAY describe = ["DELAY", "250"] -> only col2 filled.
        assert_eq!(rows[1].col2, "250");
        assert_eq!(rows[1].col3, "");
        // COMMENT describe = ["COMMENT", text] -> only col2 filled.
        assert_eq!(rows[2].col2, "note");
        assert_eq!(rows[2].col3, "");
        assert_eq!(rows[2].col4, "");
    }

    #[test]
    fn column_zero_uses_command_name_not_describe0() {
        // Several commands' describe()[0] drifted from CommandName in C#;
        // the list must show CommandName regardless.
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            MouseCommand {
                mouse_event_code: MouseEventCodes::Wheel,
                wheel_delta: 120,
                ..Default::default()
            },
        );
        let rows = rows_from_collection(&coll);
        assert_eq!(rows[0].name, "MOUSE");
        assert_eq!(rows[0].col2, "Wheel");
    }

    #[test]
    fn icon_map_matches_csharp_icon_index_for() {
        // Spot-check the icon-index port (FormatListItemInternal).
        assert_eq!(icon_index_for("PLAY MACRO"), 1);
        assert_eq!(icon_index_for("MOUSE"), 3);
        assert_eq!(icon_index_for("KEYBOARD"), 4);
        assert_eq!(icon_index_for("BREAKPOINT"), 5);
        assert_eq!(icon_index_for("PAUSE PLAYBACK"), 5);
        assert_eq!(icon_index_for("LABEL"), 6);
        assert_eq!(icon_index_for("GOTO"), 7);
        assert_eq!(icon_index_for("WAIT FOR WINDOW"), 8);
        assert_eq!(icon_index_for("MESSAGE BOX"), 9);
        assert_eq!(icon_index_for("OPEN FILE"), 10);
        assert_eq!(icon_index_for("OPEN URL"), 11);
        assert_eq!(icon_index_for("TYPE TEXT"), 12);
        assert_eq!(icon_index_for("TYPE DATE"), 12);
        assert_eq!(icon_index_for("TYPE ENVIRONMENT"), 12);
        assert_eq!(icon_index_for("CLEAR CLIPBOARD"), 15);
        assert_eq!(icon_index_for("COPY FILE"), 16);
        assert_eq!(icon_index_for("INCREMENT CLIPBOARD"), 16);
        assert_eq!(icon_index_for("PASTE"), 16);
        assert_eq!(icon_index_for("SET CLIPBOARD"), 16);
        assert_eq!(icon_index_for("SHUTDOWN"), 18);
        assert_eq!(icon_index_for("CLOSE WINDOW"), 19);
        assert_eq!(icon_index_for("MOVE WINDOW"), 21);
        assert_eq!(icon_index_for("SWITCH TO WINDOW"), 21);
        assert_eq!(icon_index_for("WAIT FOR USER"), 24);
        for name in [
            "ELSE",
            "END IF",
            "IF CLIPBOARD EQUALS",
            "IF ITERATION EQUALS",
            "IF FILE EXISTS",
            "IF MESSAGE",
            "IF PIXEL COLOR EQUALS",
            "IF PROCESS EXISTS",
            "IF WINDOW EXISTS",
            "IF WINDOW IN FOCUS",
        ] {
            assert_eq!(icon_index_for(name), 25, "{name}");
        }
        assert_eq!(icon_index_for("DELETE FILE"), 27);
        assert_eq!(icon_index_for("DELAY"), 28);
        assert_eq!(icon_index_for("WAIT FOR CURSOR"), 28);
        for name in ["END REPEAT", "EXIT LOOP", "REPEAT"] {
            assert_eq!(icon_index_for(name), 29, "{name}");
        }
        assert_eq!(icon_index_for("DIAL-UP/VPN"), 30);
        for name in ["FIND PIXEL", "IF PIXEL FOUND"] {
            assert_eq!(icon_index_for(name), 31, "{name}");
        }
        assert_eq!(icon_index_for("WAIT FOR PROCESS"), 32);
        assert_eq!(icon_index_for("COMMENT"), 33);
        for name in ["FIND IMAGE", "IF IMAGE"] {
            assert_eq!(icon_index_for(name), 34, "{name}");
        }
        assert_eq!(icon_index_for("RUN CSHARP"), 35);
        assert_eq!(icon_index_for("STUB"), -1);
        assert_eq!(icon_index_for("NOT A COMMAND"), -1);
    }

    #[test]
    fn icons_resolve_to_real_assets() {
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, delay(1)); // icon28
        add(&mut coll, CommentCommand { text: "x".into() }); // icon33
        add(&mut coll, Stub); // no icon
        let rows = rows_from_collection(&coll);
        // Loaded icons are embedded (real 16x16 size, no file path);
        // the unmapped STUB gets the default (empty) image like
        // `ImgIndex == -1`.
        assert_eq!(rows[0].icon.size().width, 16);
        assert_eq!(rows[1].icon.size().width, 16);
        assert!(rows[0].icon.path().is_none());
        assert_eq!(rows[2].icon.size().width, 0);
        // Every mapped index must have a real embedded 16x16 asset.
        for idx in [
            1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 15, 16, 18, 19, 21, 24, 25, 27, 28, 29, 30, 31, 32,
            33, 34, 35,
        ] {
            assert!(
                crate::icons::embedded_icon_bytes(&format!("icon{idx:02}")).is_some(),
                "missing embedded icon{idx:02}"
            );
        }
    }

    #[test]
    fn icons_are_cached_per_image_index() {
        // Reference `imgListCmd` ImageList: one decoded image per ImageIndex,
        // shared by every row that maps to it. Commands sharing an index
        // (DELAY + WAIT FOR CURSOR -> 28, the IF* family -> 25, ...) must
        // hand out the SAME cached `slint::Image`, and repeat lookups must
        // not re-decode (no per-row decode).
        assert_eq!(icon_for("DELAY"), icon_for("WAIT FOR CURSOR"));
        assert_eq!(icon_for("IF MESSAGE"), icon_for("IF WINDOW EXISTS"));
        assert_eq!(icon_for("COPY FILE"), icon_for("PASTE"));
        // Distinct indices -> distinct images.
        assert_ne!(icon_for("DELAY"), icon_for("COMMENT"));
        // Unmapped commands keep the empty image and never touch the cache.
        // (`ImageInner::None` is never `==` itself — Slint's PartialEq
        // returns false for the `_` arm — so check pathlessness instead.)
        assert!(icon_for("STUB").path().is_none());
        ICON_CACHE.with(|c| assert!(c.borrow().len() <= 36));
    }

    #[test]
    fn click_selection_semantics() {
        // Plain click selects only the row.
        let (sel, anchor) = click_selection(&[0, 1, 2], 2, false, false, 0, 5);
        assert_eq!(sel, vec![2]);
        assert_eq!(anchor, 2);
        // Ctrl toggles.
        let (sel, _) = click_selection(&[1, 3], 3, true, false, 1, 5);
        assert_eq!(sel, vec![1]);
        let (sel, _) = click_selection(&[1], 4, true, false, 1, 5);
        assert_eq!(sel, vec![1, 4]);
        // Shift selects anchor..=index range, anchor unchanged.
        let (sel, anchor) = click_selection(&[4], 1, false, true, 3, 5);
        assert_eq!(sel, vec![1, 2, 3]);
        assert_eq!(anchor, 3);
        // Out-of-range index is ignored.
        let (sel, anchor) = click_selection(&[0], 9, false, false, 0, 3);
        assert_eq!(sel, vec![0]);
        assert_eq!(anchor, 0);
    }

    #[test]
    fn click_selection_ctrl_shift_adds_range_and_drops_stale_rows() {
        // Ctrl+Shift+click adds the anchor..=index range to the
        // existing selection instead of replacing it: rows picked
        // with earlier Ctrl+clicks must survive, and the anchor
        // stays put so the range can be re-extended.
        let (sel, anchor) = click_selection(&[0, 5], 8, true, true, 5, 10);
        assert_eq!(sel, vec![0, 5, 6, 7, 8]);
        assert_eq!(anchor, 5);
        // Same upwards, overlapping the existing selection.
        let (sel, anchor) = click_selection(&[0, 5, 9], 3, true, true, 5, 10);
        assert_eq!(sel, vec![0, 3, 4, 5, 9]);
        assert_eq!(anchor, 5);
        // A stale anchor leaves no range origin: Ctrl+Shift falls
        // back to the Ctrl toggle rather than ranging from a row
        // that no longer exists.
        let (sel, anchor) = click_selection(&[0], 2, true, true, 99, 5);
        assert_eq!(sel, vec![0, 2]);
        assert_eq!(anchor, 2);
        // Stale rows past the current count (the list shrank under
        // the selection) must not ride along on a Ctrl+click: the
        // phantom index would keep counting as selected while no
        // row shows it.
        let (sel, _) = click_selection(&[0, 9], 1, true, false, 0, 5);
        assert_eq!(sel, vec![0, 1]);
        let (sel, _) = click_selection(&[0, 9], 3, true, true, 0, 5);
        assert_eq!(sel, vec![0, 1, 2, 3]);
    }

    #[test]
    fn click_selection_collapses_multi_selection_on_plain_release() {
        // Plain press+release (no drag) on an already-selected row emits
        // `selection-changed(i, false, false)` on mouse-up — the the desktop UI
        // ListView collapses the multi-selection to the clicked row and
        // moves the anchor, exactly like a plain click_selection call.
        let (sel, anchor) = click_selection(&[0, 2, 4], 2, false, false, 0, 6);
        assert_eq!(sel, vec![2]);
        assert_eq!(anchor, 2);
        // The empty-area deselect sentinel is `selection-changed(-1)`;
        // select-none itself is `apply_selection(rows, &[])` — both
        // covered by the roundtrip/empty cases above and below.
        let mut rows = vec![CommandRow {
            name: SharedString::default(),
            col2: SharedString::default(),
            col3: SharedString::default(),
            col4: SharedString::default(),
            icon: slint::Image::default(),
            color: DETAIL_BLACK,
            detail_color: DETAIL_BLACK,
            indent: 0,
            selected: true,
        }];
        apply_selection(&mut rows, &[]);
        assert!(selected_indices(&rows).is_empty());
    }

    #[test]
    fn marquee_selection_semantics() {
        // Plain marquee replaces; empty rectangle selects nothing.
        assert_eq!(marquee_selection(&[0], 2, 4, false, 6), vec![2, 3, 4]);
        assert!(marquee_selection(&[0], -1, -1, false, 6).is_empty());
        // Ctrl/Shift marquee unions with the pre-drag selection
        // (deduped, sorted) — Shift is pinned as additive-union, not
        // toggle and not an anchor range (see fn doc).
        assert_eq!(marquee_selection(&[0, 3], 2, 4, true, 6), vec![0, 2, 3, 4]);
        assert_eq!(marquee_selection(&[0, 3], -1, -1, true, 6), vec![0, 3]);
        assert_eq!(marquee_selection(&[3, 0, 3], 3, 3, true, 6), vec![0, 3]);
        // Recomputing from the same snapshot as the rectangle shrinks
        // deselects rows it no longer covers; additive keeps `base`.
        assert_eq!(marquee_selection(&[0], 2, 3, false, 6), vec![2, 3]);
        assert_eq!(marquee_selection(&[0], 2, 3, true, 6), vec![0, 2, 3]);
        // Bounds intersect the row range; empty list stays empty.
        assert_eq!(marquee_selection(&[], 4, 99, false, 6), vec![4, 5]);
        assert_eq!(marquee_selection(&[], -3, 1, false, 6), vec![0, 1]);
        assert!(marquee_selection(&[0], 0, 2, true, 0).is_empty());
        // A rectangle wholly past either end intersects nothing — it
        // must not clamp onto the first/last row.
        assert!(marquee_selection(&[], 6, 9, false, 6).is_empty());
        assert!(marquee_selection(&[], -9, -6, false, 6).is_empty());
        assert_eq!(marquee_selection(&[0], 6, 9, true, 6), vec![0]);
        // Inverted bounds select nothing (additive keeps `base`).
        assert!(marquee_selection(&[0], 4, 2, false, 6).is_empty());
        assert_eq!(marquee_selection(&[0], 4, 2, true, 6), vec![0]);
        // Stale base rows past the current count are dropped.
        assert_eq!(marquee_selection(&[0, 9], 1, 1, true, 6), vec![0, 1]);
    }

    #[test]
    fn apply_selection_roundtrip() {
        let mut rows = vec![
            CommandRow {
                name: SharedString::default(),
                col2: SharedString::default(),
                col3: SharedString::default(),
                col4: SharedString::default(),
                icon: slint::Image::default(),
                color: DETAIL_BLACK,
                detail_color: DETAIL_BLACK,
                indent: 0,
                selected: false,
            };
            3
        ];
        apply_selection(&mut rows, &[0, 2, 7]);
        assert_eq!(selected_indices(&rows), vec![0, 2]);
        apply_selection(&mut rows, &[]);
        assert!(selected_indices(&rows).is_empty());
    }

    // ---- T6 / w3-perf-scale F1: command-list scale regression guard ----

    /// Icon decodes served by `icon_for` on this thread.
    /// `thread_local!` state is per-test-thread, so each test starts at 0.
    fn icon_decode_count() -> usize {
        ICON_LOADS.with(|n| n.get())
    }

    /// `pairs * 2`-line `.mcr` text alternating DELAY (icon index 28) and
    /// TYPE TEXT (icon index 12) — generated in-test like the parser
    /// fixtures; only two distinct icon indices appear.
    fn large_macro_text(pairs: usize) -> String {
        let mut text = String::with_capacity(pairs * 40);
        for i in 0..pairs {
            text.push_str(&format!("DELAY : {}\n", 5 + (i % 200)));
            text.push_str(&format!("TYPE TEXT : step {i}\n"));
        }
        text
    }

    #[test]
    fn large_refresh_decodes_each_icon_index_once() {
        // Regression guard for the per-row icon-decode bug:
        // `RefreshGrid`-equivalent `rows_from_collection` must behave like
        // the specified `imgListCmd` ImageList — one decode per ImageIndex, shared
        // by every row — not one file decode per row per refresh. The
        // pre-cache code issued ~N decodes for N rows.
        let commands = openrecorder_engine::mcr::parse_commands(&large_macro_text(1000)).unwrap();
        assert_eq!(commands.len(), 2000);
        let coll = openrecorder_engine::collection::playback_collection(commands);

        let before = icon_decode_count();
        let rows = rows_from_collection(&coll);
        let first_refresh_loads = icon_decode_count() - before;
        assert_eq!(rows.len(), 2000);
        // Exactly the two distinct indices in the fixture (DELAY -> 28,
        // TYPE TEXT -> 12); per-row decode would be ~2000.
        assert!(
            first_refresh_loads <= 2,
            "first refresh decoded {first_refresh_loads} icons for 2 distinct indices"
        );
        // Embedded icons: real size, no filesystem path.
        assert_eq!(rows[0].icon.size().width, 16);
        assert_eq!(rows[1].icon.size().width, 16);
        assert!(rows[0].icon.path().is_none());

        // The key guard: repeat refreshes are pure cache hits — zero new
        // decodes regardless of row count.
        for refresh in 0..2 {
            let before = icon_decode_count();
            let rows = rows_from_collection(&coll);
            assert_eq!(rows.len(), 2000);
            assert_eq!(
                icon_decode_count() - before,
                0,
                "refresh {refresh} re-decoded icons — ICON_CACHE regression"
            );
        }
        // Still bounded by the 36-slot ImageList index space overall.
        ICON_CACHE.with(|c| assert!(c.borrow().len() <= 36));
    }

    #[test]
    fn large_refresh_row_model_cost_is_bounded() {
        // Pin the row-model build cost the virtualized ListView repeater
        // relies on: `rows_from_collection` is O(n) in commands — one
        // `try_lock` + `describe()` + cached `slint::Image` clone per row.
        // The bound is deliberately loose (2s for 2000 rows): it only needs
        // to catch super-linear rebuilds or per-row I/O regressions, not
        // microbenchmark the host.
        let commands = openrecorder_engine::mcr::parse_commands(&large_macro_text(1000)).unwrap();
        let coll = openrecorder_engine::collection::playback_collection(commands);

        // Warm the icon cache + indent book, then time a steady-state
        // refresh — the path every UI tick takes.
        let _ = rows_from_collection(&coll);
        let start = std::time::Instant::now();
        let rows = rows_from_collection(&coll);
        let elapsed = start.elapsed();
        assert_eq!(rows.len(), 2000);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "rows_from_collection took {elapsed:?} for 2000 rows"
        );
        // Row fields are fully populated at scale (describe split intact).
        assert_eq!(rows[0].name, "DELAY");
        assert_eq!(rows[0].col2, "5");
        assert_eq!(rows[1].name, "TYPE TEXT");
        assert_eq!(rows[1].col2, "step 0");
    }

    /// Shrinking the main window keeps the scroll offset, so a
    /// selected/focused row near the viewport bottom is cut off
    /// and Edit/Delete/Play-from-cursor act on it invisibly. The
    /// shell tick must reveal it (minimum scroll) — but only
    /// when the shrink itself hid it, never yanking back a row
    /// the user scrolled away from. Row pitch 17px: row 9 spans
    /// y 153..170.
    #[test]
    fn resize_reveal_on_shrink() {
        // Exactly fitting at 170px, cut off at 136px: reveal.
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Partly clipped already, shrink clips more: reveal.
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 160.0, 136.0, 0.0),
            Some(9)
        );
        // Scrolled viewport (rows 5..15 visible), selection head
        // is the last visible row: reveal it.
        assert_eq!(
            resize_reveal_target(&[14], Some(14), 170.0, 136.0, 85.0),
            Some(14)
        );
        // Shift range 2..=9: head stays visible, focused bottom
        // end is clipped — reveal the focused row.
        assert_eq!(
            resize_reveal_target(&[2, 3, 4, 5, 6, 7, 8, 9], Some(9), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Ctrl+arrow focus moved up to a visible row while the
        // selection sits at the clipped bottom: the selection
        // head (Edit/Delete/Play target) is revealed.
        assert_eq!(
            resize_reveal_target(&[9], Some(2), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Both candidates clipped: the bottommost clipped row
        // wins — pinning it to the viewport bottom keeps the
        // head visible above it, while revealing the head alone
        // would leave the row below it clipped.
        assert_eq!(
            resize_reveal_target(&[8, 9], Some(9), 170.0, 102.0, 0.0),
            Some(9)
        );
        // A visible head/focus must not mask a clipped selected
        // row: non-contiguous selection whose last Ctrl+click
        // landed on the visible row, and a Shift+Up range whose
        // focus sits at its visible top end.
        assert_eq!(
            resize_reveal_target(&[2, 9], Some(2), 170.0, 136.0, 0.0),
            Some(9)
        );
        assert_eq!(
            resize_reveal_target(&[7, 8, 9], Some(7), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Span taller than the viewport (Select All, current
        // unset): only rows visible before the shrink count.
        // From the top, the bottommost of those is row 9 — the
        // rows already below the viewport are not yanked in.
        let all: Vec<usize> = (0..20).collect();
        assert_eq!(resize_reveal_target(&all, None, 170.0, 136.0, 0.0), Some(9));
        // Viewed from the bottom rows, the shrink clips the last
        // row even though the selection head is far above.
        assert_eq!(
            resize_reveal_target(&all, None, 170.0, 136.0, 170.0),
            Some(19)
        );
        // A selected row already scrolled away below is not
        // yanked back by a shrink that leaves the visible
        // selection untouched.
        assert_eq!(
            resize_reveal_target(&[2, 19], Some(2), 170.0, 136.0, 0.0),
            None
        );
        // No focused row (Select All leaves current unset): the
        // selection alone decides.
        assert_eq!(resize_reveal_target(&[9], None, 170.0, 136.0, 0.0), Some(9));
        // No selection, focused row clipped: reveal the focus.
        assert_eq!(
            resize_reveal_target(&[], Some(9), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Still fully visible after the shrink: no scroll.
        assert_eq!(resize_reveal_target(&[5], Some(5), 170.0, 136.0, 0.0), None);
        // Grow, same height and sub-pixel shrink: no scroll.
        assert_eq!(resize_reveal_target(&[9], Some(9), 136.0, 170.0, 0.0), None);
        assert_eq!(resize_reveal_target(&[9], Some(9), 170.0, 170.0, 0.0), None);
        assert_eq!(resize_reveal_target(&[9], Some(9), 170.0, 169.8, 0.0), None);
        // Already scrolled away below / above before the shrink
        // (wheel, scrollbar or marquee auto-scroll): resizing
        // must not fight the manual scroll.
        assert_eq!(resize_reveal_target(&[9], Some(9), 85.0, 68.0, 0.0), None);
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 170.0, 136.0, 170.0),
            None
        );
        // Nothing selected or focused: keep the viewport as-is.
        assert_eq!(resize_reveal_target(&[], None, 170.0, 136.0, 0.0), None);
        // Row clipped at the TOP edge only (scrolled so just its
        // bottom 10px show): a shrink does not clip its bottom,
        // so no yank either.
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 170.0, 136.0, 160.0),
            None
        );
        // Continuous drag-shrink: each step reveals again. Step 1
        // (170 -> 153) reveals row 9; minimum scroll pins its
        // bottom to the viewport bottom (scroll 17). Step 2
        // (153 -> 136, baseline updated to 153) finds it visible
        // at the old height and clipped at the new one.
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 170.0, 153.0, 0.0),
            Some(9)
        );
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 153.0, 136.0, 17.0),
            Some(9)
        );
        // Grow then shrink back: the grow itself never scrolls,
        // and the shrink is judged from the grown baseline.
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 136.0, 170.0, 17.0),
            None
        );
        assert_eq!(
            resize_reveal_target(&[9], Some(9), 170.0, 136.0, 17.0),
            Some(9)
        );

        // The window-bound tick wiring is pinned at source level:
        // it must poll the viewport height against a baseline and
        // read the scroll offset (needles assembled so this
        // test's own source does not count).
        let main = include_str!("main.rs");
        assert!(
            main.contains(concat!("last_list_", "viewport_h")),
            "shell tick must track a viewport-height baseline for shrink detection"
        );
        assert!(
            main.contains(concat!("get_command_list_scroll", "_y()")),
            "shell tick must read the scroll offset so a manually scrolled-away row is left alone"
        );
        let list = include_str!("../ui/command_list.slint");
        assert!(
            list.contains(concat!("out property <length> list-", "viewport-h")),
            "command list must expose its rows viewport height"
        );
        assert!(
            list.contains(concat!("out property <length> list-", "scroll-y")),
            "command list must expose its rows scroll offset"
        );
    }

    /// Removing rows above a surviving selected/focused row
    /// (removal-only undo/redo) shifts it up under a fixed scroll
    /// offset, so it can slide above the viewport and
    /// Edit/Delete/Play-from-cursor then act on it invisibly.
    /// The removal must reveal it (minimum scroll) — but only
    /// when the removal itself hid it, never yanking back a row
    /// the user scrolled away from. Row pitch 17px; the viewport
    /// below is 170px (10 rows) scrolled to row 5 (85px), so
    /// rows 5..15 are visible.
    #[test]
    fn removal_reveals_shifted_selection() {
        // Five rows above the selection removed: the head was
        // row 8 (visible), now row 3 (above the viewport).
        // Reveal the head; top-aligning it brings row 7 back too.
        assert_eq!(
            removal_reveal_target(&[3, 7], Some(7), &[0, 1, 2, 3, 4], 100, 85.0, 170.0),
            Some(3)
        );
        // A scrolled-away head must not mask the focused row the
        // removal hid: head row 0 was already above the viewport
        // before, focus was row 12 (visible) and is now row 4.
        assert_eq!(
            removal_reveal_target(
                &[0, 4],
                Some(4),
                &[1, 2, 3, 4, 5, 6, 7, 8],
                100,
                85.0,
                170.0
            ),
            Some(4)
        );
        // Selection still visible after the shift: no scroll.
        assert_eq!(
            removal_reveal_target(&[6], Some(6), &[0], 100, 85.0, 170.0),
            None
        );
        // Already scrolled away above before the removal: the
        // removal shifted it further up, but undo/redo must not
        // fight the manual scroll.
        assert_eq!(
            removal_reveal_target(&[2], Some(2), &[0, 1], 100, 85.0, 170.0),
            None
        );
        // Removal only below the selection: it did not move, so
        // a row left partly clipped at the top stays put.
        assert_eq!(
            removal_reveal_target(&[5], Some(5), &[20, 21], 100, 93.0, 170.0),
            None
        );
        // Nothing removed / nothing left / unlaid-out viewport:
        // no reveal.
        assert_eq!(
            removal_reveal_target(&[3], Some(3), &[], 100, 85.0, 170.0),
            None
        );
        assert_eq!(removal_reveal_target(&[], None, &[0], 0, 85.0, 170.0), None);
        assert_eq!(
            removal_reveal_target(&[3], Some(3), &[0], 100, 85.0, 0.0),
            None
        );
        assert_eq!(
            removal_reveal_target(&[3], Some(3), &[0], 100, 85.0, f32::NAN),
            None
        );
        // Failing a hidden candidate, a viewport stranded past
        // the shrunken content clamps to the content bottom:
        // 12 rows, max scroll 34px, first row at/past it is 2.
        assert_eq!(
            removal_reveal_target(&[11], Some(11), &[0], 12, 300.0, 170.0),
            Some(2)
        );

        // The stranded clamp on its own (shorter macro loaded /
        // New while scrolled deep): a one-row list reveals row 0
        // so it is not left above a blank viewport.
        assert_eq!(stranded_clamp_target(1, 170.0, 500.0), Some(0));
        assert_eq!(stranded_clamp_target(12, 170.0, 300.0), Some(2));
        // In-range offsets, an empty list and an unlaid-out
        // viewport never clamp.
        assert_eq!(stranded_clamp_target(100, 170.0, 85.0), None);
        assert_eq!(stranded_clamp_target(12, 170.0, 34.0), None);
        assert_eq!(stranded_clamp_target(0, 170.0, 500.0), None);
        assert_eq!(stranded_clamp_target(1, 0.0, 500.0), None);
        assert_eq!(stranded_clamp_target(1, f32::NAN, 500.0), None);

        // The shell-tick wiring is pinned at source level: it
        // must consume the recorded removal positions and run the
        // stranded clamp (needles assembled so this test's own
        // source does not count).
        let main = include_str!("main.rs");
        assert!(
            main.contains(concat!("take_pending_removal_", "positions()")),
            "shell tick must consume recorded removal positions for the reveal"
        );
        assert!(
            main.contains(concat!("removal_reveal_", "target(")),
            "shell tick must reveal a selection a removal hid above the viewport"
        );
        assert!(
            main.contains(concat!("stranded_clamp_", "target(")),
            "shell tick must clamp a viewport stranded past shrunken content"
        );
    }

    /// Move up/down and undo/redo of a move/drag leave the
    /// moved rows selected at indices with no reveal queued, so a row
    /// dragged across a long macro jumped back outside the
    /// viewport on Ctrl+Z (or out the other side on redo) while
    /// Edit/Delete/Play-from-cursor acted on it invisibly. The
    /// reorder must reveal it (minimum scroll) — but only when
    /// the reorder itself hid it, never yanking back a row the
    /// user scrolled away from. Row pitch 17px; the viewport
    /// below is 170px (10 rows) scrolled to row 5 (85px), so
    /// rows 5..15 are visible.
    #[test]
    fn reorder_reveals_moved_selection() {
        // Undo of a drag to the bottom: the rows were 12,13
        // (visible), now 2,3 (above the viewport). The anchor
        // head wins; top-aligning it brings row 3 back too.
        assert_eq!(
            reorder_reveal_target(&[(12, 2), (13, 3)], Some(2), 100, 85.0, 170.0),
            Some(2)
        );
        // Redo of the same drag: was 6,7 (visible), now 20,21
        // (below). The anchor head wins even though revealing
        // row 21 would show both — the anchor is the priority
        // row (and the Edit target after an undo/redo).
        assert_eq!(
            reorder_reveal_target(&[(6, 20), (7, 21)], Some(20), 100, 85.0, 170.0),
            Some(20)
        );
        // Move down one at the viewport bottom: row 14 was the
        // last visible row, now 15 is clipped below.
        assert_eq!(
            reorder_reveal_target(&[(14, 15)], Some(15), 100, 85.0, 170.0),
            Some(15)
        );
        // Partly clipped at the top before (scroll 93px), moved
        // up out of view: reveal.
        assert_eq!(
            reorder_reveal_target(&[(5, 4)], Some(4), 100, 93.0, 170.0),
            Some(4)
        );
        // Still visible after the move: no scroll.
        assert_eq!(
            reorder_reveal_target(&[(8, 9)], Some(9), 100, 85.0, 170.0),
            None
        );
        // Already scrolled away before the reorder: it moved
        // further out, but a reorder must not fight the manual
        // scroll.
        assert_eq!(
            reorder_reveal_target(&[(2, 0)], Some(0), 100, 85.0, 170.0),
            None
        );
        assert_eq!(
            reorder_reveal_target(&[(30, 40)], Some(40), 100, 85.0, 170.0),
            None
        );
        // Did not move (undo of a reorder already undone by
        // hand selects the rows where they sit): a scrolled-away
        // selection stays put.
        assert_eq!(
            reorder_reveal_target(&[(2, 2)], Some(2), 100, 85.0, 170.0),
            None
        );
        // A scrolled-away anchor must not mask a selected row
        // the reorder hid above the viewport.
        assert_eq!(
            reorder_reveal_target(&[(1, 0), (12, 3)], Some(0), 100, 85.0, 170.0),
            Some(3)
        );
        // Anchor visible, another selected row hidden below but
        // within a viewport span of it: reveal the stray —
        // bottom-aligning row 15 keeps anchor row 10 visible.
        assert_eq!(
            reorder_reveal_target(&[(10, 10), (12, 15)], Some(10), 100, 85.0, 170.0),
            Some(15)
        );
        // Anchor visible, stray scattered further than a
        // viewport away: revealing it would scroll the anchor
        // out, so the anchor stays and the stray remains the
        // residual. Same above the viewport.
        assert_eq!(
            reorder_reveal_target(&[(10, 10), (12, 40)], Some(10), 100, 85.0, 170.0),
            None
        );
        assert_eq!(
            reorder_reveal_target(&[(10, 10), (12, 0)], Some(10), 100, 85.0, 170.0),
            None
        );
        // Move a multi-row block past either edge: the anchor
        // stays visible, the clipped far end is revealed
        // without scrolling the anchor out.
        assert_eq!(
            reorder_reveal_target(&[(12, 13), (13, 14), (14, 15)], Some(13), 100, 85.0, 170.0),
            Some(15)
        );
        assert_eq!(
            reorder_reveal_target(&[(5, 4), (6, 5)], Some(5), 100, 85.0, 170.0),
            Some(4)
        );
        // Anchor itself hidden by the move while the focus end
        // stays visible (span taller than the viewport): the
        // anchor wins outright.
        assert_eq!(
            reorder_reveal_target(&[(14, 15), (5, 6)], Some(15), 100, 85.0, 170.0),
            Some(15)
        );
        // No priority row: rows hidden above reveal the topmost, rows
        // hidden below the bottommost (minimum scroll brings
        // the rest of that side back).
        assert_eq!(
            reorder_reveal_target(&[(12, 2), (13, 30)], None, 100, 85.0, 170.0),
            Some(2)
        );
        assert_eq!(
            reorder_reveal_target(&[(6, 20), (7, 21)], None, 100, 85.0, 170.0),
            Some(21)
        );
        // Nothing recorded / nothing left / unlaid-out viewport:
        // no reveal.
        assert_eq!(reorder_reveal_target(&[], None, 100, 85.0, 170.0), None);
        assert_eq!(
            reorder_reveal_target(&[(12, 2)], Some(2), 0, 85.0, 170.0),
            None
        );
        assert_eq!(
            reorder_reveal_target(&[(12, 2)], Some(2), 100, 85.0, 0.0),
            None
        );
        assert_eq!(
            reorder_reveal_target(&[(12, 2)], Some(2), 100, 85.0, f32::NAN),
            None
        );

        // The shell-tick wiring is pinned at source level: it
        // must consume the recorded reorder candidates (needles
        // assembled so this test's own source does not count).
        let main = include_str!("main.rs");
        assert!(
            main.contains(concat!("take_pending_reorder_", "candidates()")),
            "shell tick must consume recorded reorder candidates for the reveal"
        );
        assert!(
            main.contains(concat!("reorder_reveal_", "target(")),
            "shell tick must reveal a selection a reorder hid outside the viewport"
        );
    }

    #[test]
    fn detail_columns_flatten_control_chars_to_one_line() {
        // Multi-line payloads (MESSAGE BOX body with CRLF, tabs,
        // NUL/bell from a pasted title or path) must not paint a
        // second line over the row below or truncate at a NUL:
        // each control char becomes a space, CRLF counts once.
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            MessageBoxCommand {
                message_text: "line1\r\nline2\tcol\0end\u{7}".into(),
            },
        );
        add(
            &mut coll,
            CommentCommand {
                text: "a\n\nb\rc".into(),
            },
        );
        // Wide/combining unicode and long text pass through
        // untouched (horizontal clipping is the list's job).
        let wide = "日本語🎉 e\u{301} ".repeat(50);
        add(&mut coll, CommentCommand { text: wide.clone() });
        // The Unicode line/paragraph separators are mandatory line
        // breaks but not control characters: a TYPE TEXT payload
        // carrying them (pasted from a web page/PDF or loaded from
        // a macro file) must flatten to the same one-line gap Find
        // already reads them as, not paint over the row below.
        add(
            &mut coll,
            TypeTextCommand {
                text: "alpha\u{2028}beta\u{2029}gamma".into(),
            },
        );

        let rows = rows_from_collection(&coll);
        assert_eq!(rows[0].col2, "line1 line2 col end ");
        assert_eq!(rows[1].col2, "a  b c");
        assert_eq!(rows[2].col2, wide.as_str());
        assert_eq!(rows[3].col2, "alpha beta gamma");
        for row in &rows {
            assert!(!row.col2.chars().any(char::is_control));
            assert!(!row.col2.contains(['\u{2028}', '\u{2029}']));
        }
    }

    #[test]
    fn detail_columns_escape_bidi_and_invisible_chars() {
        // The command list is where a user inspects a shared macro
        // before playing it: a bidi override in a detail column
        // visually reorders the payload (a path/text can read as a
        // different name than it carries), and a zero-width char
        // hides inside it. Every other display surface (launcher
        // row, Recent, window title, notices) escapes these; the
        // detail columns must too. Joining ZWJ (emoji sequence)
        // and ordinary RTL letters render as written.
        let mut coll = MacroCommandsCollection::new();
        add(
            &mut coll,
            CommentCommand {
                text: "safe\u{202e}txt.exe".into(),
            },
        );
        add(
            &mut coll,
            CommentCommand {
                text: "a\u{200b}b\u{2066}c".into(),
            },
        );
        add(
            &mut coll,
            CommentCommand {
                text: "family \u{1f468}\u{200d}\u{1f469} \u{05e9}\u{05dc}\u{05d5}\u{05dd}".into(),
            },
        );

        let rows = rows_from_collection(&coll);
        assert_eq!(rows[0].col2, "safe\\u{202e}txt.exe");
        assert_eq!(rows[1].col2, "a\\u{200b}b\\u{2066}c");
        assert_eq!(
            rows[2].col2,
            "family \u{1f468}\u{200d}\u{1f469} \u{05e9}\u{05dc}\u{05d5}\u{05dd}"
        );
    }

    #[test]
    fn row_accessible_name_carries_nesting_level() {
        // Indent is the only visible sign that a row sits inside an
        // IF/REPEAT body (runs conditionally / repeatedly) rather
        // than at top level. The row's accessible name was just the
        // command name, so a screen-reader user inspecting a macro
        // heard nested and top-level rows identically and had to
        // count IF/ENDIF announcements to reconstruct the structure
        // sighted users see at a glance. Slint has no item-level
        // accessible property, so the level rides in the name;
        // top-level rows keep the plain name.
        let list = include_str!("../ui/command_list.slint");
        assert!(
            list.contains(
                "+ (row.indent > 0 ? \", nesting level \" + row.indent : \"\");"
            ),
            "command row accessible name must carry its nesting level"
        );
    }

    #[test]
    fn placeholder_row_has_meaningful_accessible_name() {
        // While a command is running (or being edited elsewhere) its
        // mutex is held, so the row is a visually blank placeholder
        // that keeps indices aligned. Its name and detail columns
        // are all empty, so an accessible name taken straight from
        // the name announced nothing at all for that row (or just
        // ", nesting level N" when nested) — a screen-reader user
        // moving through the list during playback hit a silent row
        // with no sign a command was there. The accessible name
        // must fall back to a meaningful label for the blank row
        // while the visible row stays blank and normal rows keep
        // their plain name (plus nesting level).
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, delay(100));
        let held = coll.commands()[0].lock().unwrap();
        let rows = rows_from_collection(&coll);
        drop(held);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "", "placeholder row stays visually blank");
        assert_eq!(rows[0].col2, "");
        assert_eq!(rows[0].col3, "");
        assert_eq!(rows[0].col4, "");
        let list = include_str!("../ui/command_list.slint");
        assert!(
            list.contains(
                "accessible-label: (row.name == \"\" \
                 ? \"Command (details unavailable)\" : row.name) \
                 + (row.indent > 0 ? \", nesting level \" + row.indent : \"\");"
            ),
            "blank placeholder row must get a meaningful accessible name"
        );
    }

    #[test]
    fn row_accessible_description_marks_column_boundaries() {
        // The detail columns were joined with a single space for the
        // accessible description — the same character the values
        // themselves contain. COPY FILE from "a b" to "c" and from
        // "a" to "b c" both announced as "a b c", OPEN FILE's
        // filename ran into its arguments, and a WAIT FOR WINDOW
        // caption ending in "appear" was indistinguishable from the
        // appear/disappear column that follows it; empty columns
        // added stray spaces (a placeholder row's description was
        // two spaces). Sighted users see the column grid; the
        // description must mark each boundary with a separator a
        // screen reader pauses on, and skip empty columns so no
        // phantom boundary is announced.
        let list = include_str!("../ui/command_list.slint");
        assert!(
            list.contains(
                "accessible-description: row.col2 \
                 + (row.col2 != \"\" && row.col3 != \"\" ? \"; \" : \"\") + row.col3 \
                 + ((row.col2 != \"\" || row.col3 != \"\") && row.col4 != \"\" ? \"; \" : \"\") \
                 + row.col4;"
            ),
            "command row accessible description must separate detail columns"
        );
    }

    #[test]
    fn click_selection_out_of_range_drops_phantom_rows() {
        // A click for a row that no longer exists is ignored, but
        // stale/duplicate selection entries must not survive it
        // (every other branch already drops rows past `count`).
        let (sel, anchor) = click_selection(&[9, 0, 0, 3], 9, false, false, 0, 5);
        assert_eq!(sel, vec![0, 3]);
        assert_eq!(anchor, 0);
        // Empty list: no phantom selection at all.
        let (sel, _) = click_selection(&[0], 0, true, true, 0, 0);
        assert!(sel.is_empty());
    }

    #[test]
    fn reveal_targets_never_return_phantom_rows() {
        // Removal: the only candidate is stale (row 5 of 5), so
        // the stranded-viewport clamp must still run instead of
        // a phantom reveal the list would discard.
        assert_eq!(
            removal_reveal_target(&[5], Some(5), &[0], 5, 100.0, 170.0),
            Some(0)
        );
        // Reorder: a stale priority row must not win over (or
        // mask) a real row the reorder hid above the viewport.
        assert_eq!(
            reorder_reveal_target(&[(12, 2), (6, 20)], Some(20), 10, 85.0, 170.0),
            Some(2)
        );
    }

    #[test]
    fn indent_remove_range_extreme_start_does_not_panic() {
        let mut coll = MacroCommandsCollection::new();
        add(&mut coll, delay(1));
        add(&mut coll, CommentCommand { text: "x".into() });
        let removed = vec![coll.get(0).cloned().unwrap()];
        // `start + removed.len()` overflowed here in debug builds.
        indent_note_remove_range(&coll, usize::MAX, &removed);
        // The book self-heals on next access; rows stay aligned.
        assert_eq!(indents_of(&coll), vec![0, 0]);
    }

    /// Minimising/hiding inside the tick window used to consume
    /// the reorder/removal candidates (and forward the explicit
    /// `EnsureVisible`) on a tick that could not reveal, so the
    /// restore left the selection outside the viewport with no
    /// reveal queued. Candidates must defer to the first
    /// presented tick and be consumed exactly once there.
    #[test]
    fn reveal_candidates_defer_until_presented() {
        // Presented: shown with a laid-out viewport.
        assert!(reveal_tick_presented(true, 170.0));
        // Hidden/minimised/tray/transport-hidden: defer, whatever
        // stale height the layout still reports.
        assert!(!reveal_tick_presented(false, 170.0));
        assert!(!reveal_tick_presented(false, 0.0));
        // Shown but not laid out yet (first restore tick): defer
        // rather than judge against a zero/NaN viewport and drop
        // the candidates.
        assert!(!reveal_tick_presented(true, 0.0));
        assert!(!reveal_tick_presented(true, f32::NAN));

        // Source pin: every queued-reveal consumption in the
        // shell tick sits behind the presented guard, and the
        // resize baseline is not reset by hidden ticks (a
        // restore at a smaller size must still measure the
        // shrink). Needles assembled so this test's own source
        // does not count.
        let main = include_str!("main.rs");
        let guard = main
            .find(concat!("reveal_tick_", "presented("))
            .expect("shell tick must gate reveal consumption on presented");
        for take in [
            concat!("take_pending_reorder_", "candidates()"),
            concat!("take_pending_removal_", "positions()"),
            concat!("take_ensure_", "visible()"),
        ] {
            let at = main.find(take).expect("shell tick must consume the queue");
            assert!(
                guard < at,
                "queued reveal must only be consumed on a presented tick"
            );
            // The consumption itself is conditional, not a bare
            // take whose result is then discarded while hidden.
            let window = &main[at.saturating_sub(200)..at];
            assert!(
                window.contains(concat!("if ", "presented")),
                "queued reveal consumption must be guarded by presented"
            );
        }
        assert!(
            !main.contains(concat!("last_list_viewport_h = ", "None;")),
            "hidden ticks must not consume the resize baseline"
        );
    }
}
