//! Pure mouse-state tracking and hotkey-chord matching for the macOS
//! backend (`backends/macos`).
//!
//! Compiled on every OS so the logic is unit-testable off macOS; the
//! `CGEvent` calls stay in `backends/macos/input.rs`.
//!
//! Two pieces of state the window server maintains for physical input
//! but does NOT synthesize for posted events, so the injector must
//! supply them itself:
//!
//! - Dragged vs moved: a cursor warp generates no event at all, and a
//!   posted `MouseMoved` while a button is held is not a drag — apps
//!   that track `LeftMouseDragged` (text selection, sliders, drag and
//!   drop) never see the motion. [`MacMouseTracker::move_event`]
//!   reports which event a cursor move must post given the buttons
//!   the injector currently holds.
//! - Click state: `kCGMouseEventClickState` is not derived from
//!   timing/position for posted events; without stamping it, every
//!   synthetic click reports a click count of 1 and a macro's two
//!   rapid clicks never register as a double-click.
//!   [`MacMouseTracker::note_button`] computes the count to stamp on
//!   each down/up, chaining clicks of the same button that land close
//!   together in time and position like physical input does.

use crate::primitives::{HotkeyModifiers, MouseEventCodes};

/// Default system double-click interval. The user-configured value is
/// not readable through the backend's current surface, so chaining
/// uses the platform default.
const DOUBLE_CLICK_INTERVAL_MS: i64 = 500;

/// How far (Chebyshev distance, in points) a click may land from the
/// previous one and still chain into a multi-click. Recorded
/// double-clicks rarely land on the exact same point.
const DOUBLE_CLICK_SLOP: i64 = 4;

/// Which mouse-motion event a cursor move must post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacMoveKind {
    /// No button held — plain hover motion.
    Moved,
    LeftDragged,
    RightDragged,
    OtherDragged,
}

/// Buttons currently held by the injector plus multi-click chaining
/// state. One instance per host; every injected down/up goes through
/// [`Self::note_button`] and every cursor move consults
/// [`Self::move_event`].
#[derive(Debug, Default)]
pub struct MacMouseTracker {
    /// Held state per button: [left, right, middle].
    held: [bool; 3],
    /// Click count stamped on the current press per button, so the
    /// matching release (and any drag in between) carries the same
    /// count even when it lands long after the press.
    press_count: [i64; 3],
    /// The last press that can still chain: (button index, x, y,
    /// press time in ms, its click count).
    last_press: Option<(usize, i32, i32, i64, i64)>,
}

fn button_index(code: MouseEventCodes) -> Option<(usize, bool)> {
    // (index, is_down)
    Some(match code {
        MouseEventCodes::LeftButtonDown => (0, true),
        MouseEventCodes::LeftButtonUp => (0, false),
        MouseEventCodes::RightButtonDown => (1, true),
        MouseEventCodes::RightButtonUp => (1, false),
        MouseEventCodes::MiddleButtonDown => (2, true),
        MouseEventCodes::MiddleButtonUp => (2, false),
        _ => return None,
    })
}

impl MacMouseTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one injected button transition at `(x, y)` and return
    /// the click state to stamp on its event. `None` for codes that
    /// are not a button down/up (move, wheel, synthetic click, other)
    /// — those neither stamp a count nor disturb the held state.
    pub fn note_button(
        &mut self,
        code: MouseEventCodes,
        x: i32,
        y: i32,
        now_ms: i64,
    ) -> Option<i64> {
        let (idx, down) = button_index(code)?;
        if down {
            // A press while the button is already held (a macro with
            // two downs and no up between) is not a new click — the
            // window server would never produce one — so it does not
            // chain; it re-stamps the current press count.
            if self.held[idx] {
                return Some(self.press_count[idx].max(1));
            }
            let count = match self.last_press {
                Some((last_idx, last_x, last_y, last_ms, last_count))
                    if last_idx == idx
                        && now_ms >= last_ms
                        && now_ms - last_ms <= DOUBLE_CLICK_INTERVAL_MS
                        && (i64::from(x) - i64::from(last_x)).abs() <= DOUBLE_CLICK_SLOP
                        && (i64::from(y) - i64::from(last_y)).abs() <= DOUBLE_CLICK_SLOP =>
                {
                    last_count + 1
                }
                _ => 1,
            };
            self.held[idx] = true;
            self.press_count[idx] = count;
            self.last_press = Some((idx, x, y, now_ms, count));
            Some(count)
        } else {
            self.held[idx] = false;
            // The release carries its press's count; an orphan
            // release (no press through this tracker) stamps 1.
            Some(self.press_count[idx].max(1))
        }
    }

    /// The motion event a cursor move must post right now, plus the
    /// click state to stamp on it (the held press's count for a
    /// drag, 0 for plain hover motion like physical input).
    pub fn move_event(&self) -> (MacMoveKind, i64) {
        // Left wins when several buttons are held, then right —
        // matching the order physical dragged events prioritize.
        for (idx, kind) in [
            (0, MacMoveKind::LeftDragged),
            (1, MacMoveKind::RightDragged),
            (2, MacMoveKind::OtherDragged),
        ] {
            if self.held[idx] {
                return (kind, self.press_count[idx].max(1));
            }
        }
        (MacMoveKind::Moved, 0)
    }
}

/// Pick which registered hotkey chord a keyDown fires, by index into
/// `chords` (registration order). Matching is required-modifier
/// SUBSET — `(current & mods) == mods`, extras allowed — so a lone
/// chord still fires when the user happens to hold an extra modifier.
///
/// When several chords on the same key match, the MOST SPECIFIC one
/// (most required modifiers) wins, ties broken by registration
/// order. First-match alone lets a subset chord registered earlier
/// shadow a fuller one for the whole session: abort on Ctrl+Q armed
/// before Play/Pause on Ctrl+Shift+Q (the playback registration
/// order), a WAIT FOR USER resume chord subset of the abort chord,
/// or a launcher entry subset of abort/pause (entries arm at
/// startup, playback chords later) each silently ate the fuller
/// chord's press and swallowed the event. Most-specific keeps every
/// chord reachable by pressing exactly its modifiers, in either
/// registration order, without rejecting subset pairs that the
/// exact-match Windows/Linux backends serve fine.
pub fn pick_hotkey_match(
    chords: impl IntoIterator<Item = (i32, HotkeyModifiers)>,
    vk: i32,
    current: HotkeyModifiers,
) -> Option<usize> {
    let mut best: Option<(usize, u32)> = None;
    for (idx, (hvk, mods)) in chords.into_iter().enumerate() {
        if hvk != vk || (current & mods) != mods {
            continue;
        }
        // Strictly greater replaces, so equal specificity keeps the
        // earliest registration.
        let specificity = (mods.0 as u32).count_ones();
        if best.is_none_or(|(_, best_specificity)| specificity > best_specificity) {
            best = Some((idx, specificity));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Convert a scroll event's raw axis fields (vertical, horizontal)
/// to the recorded `(delta_y, delta_x)` pair. Both axes are kept —
/// a purely horizontal scroll is a real gesture and becomes a
/// HorizontalWheel command downstream, matching what the other
/// platform recorders capture. Signs pass through unchanged so
/// playback scrolls the same direction that was recorded. `None`
/// only when neither axis moved. Out-of-range field values clamp
/// to `i32` instead of wrapping to the opposite direction.
pub fn recorded_scroll_deltas(delta_y: i64, delta_x: i64) -> Option<(i32, i32)> {
    if delta_y == 0 && delta_x == 0 {
        return None;
    }
    Some((
        delta_y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        delta_x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use MouseEventCodes as C;

    #[test]
    fn move_is_hover_until_a_button_is_held_then_drag() {
        let mut t = MacMouseTracker::new();
        assert_eq!(t.move_event(), (MacMoveKind::Moved, 0));
        t.note_button(C::LeftButtonDown, 100, 100, 0);
        assert_eq!(t.move_event(), (MacMoveKind::LeftDragged, 1));
        t.note_button(C::LeftButtonUp, 200, 100, 300);
        assert_eq!(t.move_event(), (MacMoveKind::Moved, 0));
        // Right and middle drags map to their own event kinds.
        t.note_button(C::RightButtonDown, 0, 0, 1_000);
        assert_eq!(t.move_event().0, MacMoveKind::RightDragged);
        t.note_button(C::MiddleButtonDown, 0, 0, 1_100);
        // Left is not held, so right still wins over middle.
        assert_eq!(t.move_event().0, MacMoveKind::RightDragged);
        t.note_button(C::RightButtonUp, 0, 0, 1_200);
        assert_eq!(t.move_event().0, MacMoveKind::OtherDragged);
        t.note_button(C::MiddleButtonUp, 0, 0, 1_300);
        assert_eq!(t.move_event(), (MacMoveKind::Moved, 0));
    }

    #[test]
    fn rapid_same_spot_clicks_chain_click_state() {
        let mut t = MacMouseTracker::new();
        // Two Click commands back to back: down, +80ms up, down, up.
        assert_eq!(t.note_button(C::LeftButtonDown, 100, 100, 0), Some(1));
        assert_eq!(t.note_button(C::LeftButtonUp, 100, 100, 80), Some(1));
        assert_eq!(t.note_button(C::LeftButtonDown, 101, 99, 160), Some(2));
        assert_eq!(t.note_button(C::LeftButtonUp, 101, 99, 240), Some(2));
        // A third rapid click is a triple-click.
        assert_eq!(t.note_button(C::LeftButtonDown, 100, 100, 320), Some(3));
        assert_eq!(t.note_button(C::LeftButtonUp, 100, 100, 400), Some(3));
    }

    #[test]
    fn slow_or_distant_or_other_button_clicks_do_not_chain() {
        let mut t = MacMouseTracker::new();
        assert_eq!(t.note_button(C::LeftButtonDown, 100, 100, 0), Some(1));
        assert_eq!(t.note_button(C::LeftButtonUp, 100, 100, 80), Some(1));
        // Past the double-click interval.
        assert_eq!(t.note_button(C::LeftButtonDown, 100, 100, 600), Some(1));
        assert_eq!(t.note_button(C::LeftButtonUp, 100, 100, 680), Some(1));
        // In time but far away.
        assert_eq!(t.note_button(C::LeftButtonDown, 300, 100, 760), Some(1));
        assert_eq!(t.note_button(C::LeftButtonUp, 300, 100, 840), Some(1));
        // In time and place but a different button.
        assert_eq!(t.note_button(C::RightButtonDown, 300, 100, 920), Some(1));
        assert_eq!(t.note_button(C::RightButtonUp, 300, 100, 1_000), Some(1));
    }

    #[test]
    fn release_and_drag_carry_the_press_count() {
        let mut t = MacMouseTracker::new();
        t.note_button(C::LeftButtonDown, 50, 50, 0);
        t.note_button(C::LeftButtonUp, 50, 50, 80);
        // Second press of a double-click, then held for a long drag:
        // the drag motion and the eventual release still stamp 2.
        assert_eq!(t.note_button(C::LeftButtonDown, 50, 50, 160), Some(2));
        assert_eq!(t.move_event(), (MacMoveKind::LeftDragged, 2));
        assert_eq!(t.note_button(C::LeftButtonUp, 400, 50, 5_000), Some(2));
    }

    #[test]
    fn orphan_release_and_double_down_are_safe() {
        let mut t = MacMouseTracker::new();
        // Release with no tracked press stamps 1 and holds nothing.
        assert_eq!(t.note_button(C::LeftButtonUp, 0, 0, 0), Some(1));
        assert_eq!(t.move_event(), (MacMoveKind::Moved, 0));
        // Down while already held does not chain or lose the drag.
        assert_eq!(t.note_button(C::LeftButtonDown, 10, 10, 100), Some(1));
        assert_eq!(t.note_button(C::LeftButtonDown, 10, 10, 150), Some(1));
        assert_eq!(t.move_event(), (MacMoveKind::LeftDragged, 1));
        assert_eq!(t.note_button(C::LeftButtonUp, 10, 10, 200), Some(1));
        assert_eq!(t.move_event(), (MacMoveKind::Moved, 0));
    }

    #[test]
    fn hotkey_subset_chord_does_not_shadow_fuller_chord() {
        use HotkeyModifiers as M;
        const Q: i32 = 0x51;
        // Subset registered first (abort Ctrl+Q before Play/Pause
        // Ctrl+Shift+Q; launcher entry before playback chords):
        // pressing the fuller chord must fire the fuller entry.
        let chords = [(Q, M::CONTROL), (Q, M::CONTROL | M::SHIFT)];
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL | M::SHIFT), Some(1));
        // Pressing exactly the subset still fires the subset.
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL), Some(0));
        // Fuller registered first: both presses keep their chord.
        let chords = [(Q, M::CONTROL | M::SHIFT), (Q, M::CONTROL)];
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL | M::SHIFT), Some(0));
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL), Some(1));
        // A modifier-free chord is a subset of every chord on its
        // key; it must not eat modified presses, and still fires
        // bare (and with an extra modifier when nothing fuller is
        // registered — subset semantics for a lone chord).
        let chords = [(Q, M::NONE), (Q, M::CONTROL)];
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL), Some(1));
        assert_eq!(pick_hotkey_match(chords, Q, M::NONE), Some(0));
        assert_eq!(
            pick_hotkey_match([(Q, M::CONTROL)], Q, M::CONTROL | M::SHIFT),
            Some(0)
        );
    }

    #[test]
    fn hotkey_match_ties_and_misses() {
        use HotkeyModifiers as M;
        const Q: i32 = 0x51;
        // Equal specificity, both subsets of the press (Ctrl+Q vs
        // Shift+Q, both held): registration order decides, as
        // before; each still fires on its own exact press.
        let chords = [(Q, M::CONTROL), (Q, M::SHIFT)];
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL | M::SHIFT), Some(0));
        assert_eq!(pick_hotkey_match(chords, Q, M::SHIFT), Some(1));
        // Wrong key / missing required modifier: no match, the
        // event is not swallowed.
        assert_eq!(pick_hotkey_match(chords, 0x52, M::CONTROL), None);
        assert_eq!(pick_hotkey_match(chords, Q, M::ALT), None);
        assert_eq!(pick_hotkey_match([], Q, M::CONTROL), None);
    }

    #[test]
    fn non_button_codes_do_not_disturb_state() {
        let mut t = MacMouseTracker::new();
        t.note_button(C::LeftButtonDown, 10, 10, 0);
        for code in [
            C::Move,
            C::Wheel,
            C::HorizontalWheel,
            C::Click,
            C::Other(523),
        ] {
            assert_eq!(t.note_button(code, 10, 10, 50), None);
        }
        assert_eq!(t.move_event(), (MacMoveKind::LeftDragged, 1));
    }

    #[test]
    fn recorded_scroll_keeps_both_axes_and_signs() {
        // Pure horizontal scroll must survive recording (it becomes a
        // HorizontalWheel command downstream); dropping it loses the
        // whole gesture. Signs pass through unchanged so playback
        // scrolls the same direction that was recorded.
        assert_eq!(recorded_scroll_deltas(0, 3), Some((0, 3)));
        assert_eq!(recorded_scroll_deltas(0, -3), Some((0, -3)));
        assert_eq!(recorded_scroll_deltas(-6, 3), Some((-6, 3)));
        assert_eq!(recorded_scroll_deltas(6, 0), Some((6, 0)));
        // A scroll event with no movement on either axis records
        // nothing.
        assert_eq!(recorded_scroll_deltas(0, 0), None);
        // Out-of-range field values clamp instead of wrapping to the
        // opposite direction.
        assert_eq!(
            recorded_scroll_deltas(i64::from(i32::MAX) + 1, i64::from(i32::MIN) - 1),
            Some((i32::MAX, i32::MIN))
        );
    }
}
