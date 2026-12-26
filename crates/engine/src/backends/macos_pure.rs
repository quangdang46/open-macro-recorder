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
/// `Copy` so the host can snapshot the state before noting a
/// transition and roll it back when posting the event fails —
/// otherwise a failed press would leave the tracker believing a
/// button is held (every later move becomes a drag) and a failed
/// click would still anchor multi-click chaining.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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
        // Stray stored bits can never be "held" (`current` only
        // carries the four defined flags), so an unmasked chord
        // would never fire; compare the canonical form every
        // other backend arms.
        let mods = mods.canonical();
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

/// One aux-control button transition decoded from a system-defined
/// event's `data1` field (see [`parse_aux_control_data1`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuxControlKey {
    /// VK code for the button, or `None` for aux buttons with no VK
    /// in the key table (brightness, eject, keyboard illumination,
    /// …): a real button transition the recorder treats like an
    /// unmapped key and hotkey dispatch lets pass through, so the
    /// system action still happens.
    pub vk: Option<i32>,
    /// `true` for the press, `false` for the release.
    pub down: bool,
    /// Held-key auto-repeat press (volume/brightness ramping).
    /// Consumers treat it as another down, like a repeated keyDown.
    pub repeat: bool,
}

/// Windows media/volume VK -> IOKit `NX_KEYTYPE_*` aux-control code
/// (ev_keymap.h). `None` for VKs with no aux-control equivalent
/// (MediaStop, browser/launch keys): those stay unmapped rather
/// than aliasing a different action.
pub fn vk_to_nx_keytype(vk: i32) -> Option<i64> {
    Some(match vk {
        0xAD => 7,  // VolumeMute -> NX_KEYTYPE_MUTE
        0xAE => 1,  // VolumeDown -> NX_KEYTYPE_SOUND_DOWN
        0xAF => 0,  // VolumeUp -> NX_KEYTYPE_SOUND_UP
        0xB0 => 17, // MediaNextTrack -> NX_KEYTYPE_NEXT
        0xB1 => 18, // MediaPreviousTrack -> NX_KEYTYPE_PREVIOUS
        0xB3 => 16, // MediaPlayPause -> NX_KEYTYPE_PLAY
        _ => return None,
    })
}

/// Decode the `data1` field of a system-defined aux-control event
/// (subtype 8, `NX_SUBTYPE_AUX_CONTROL_BUTTONS`) — the shape a
/// physical volume/media key press takes; these keys never arrive
/// as keyDown/keyUp. Layout: `NX_KEYTYPE_*` in the high word, key
/// state in bits 8-15 (`0xA` down / `0xB` up), auto-repeat in
/// bit 0. `None` when the state is neither down nor up (not a
/// button transition). The reverse of [`vk_to_nx_keytype`], so a
/// recorded or hotkey-matched media key is the same VK playback
/// injects.
pub fn parse_aux_control_data1(data1: i64) -> Option<AuxControlKey> {
    let down = match (data1 >> 8) & 0xFF {
        0xA => true,
        0xB => false,
        _ => return None,
    };
    let vk = match (data1 >> 16) & 0xFFFF {
        0 => Some(0xAF),  // NX_KEYTYPE_SOUND_UP -> VolumeUp
        1 => Some(0xAE),  // NX_KEYTYPE_SOUND_DOWN -> VolumeDown
        7 => Some(0xAD),  // NX_KEYTYPE_MUTE -> VolumeMute
        16 => Some(0xB3), // NX_KEYTYPE_PLAY -> MediaPlayPause
        17 => Some(0xB0), // NX_KEYTYPE_NEXT -> MediaNextTrack
        18 => Some(0xB1), // NX_KEYTYPE_PREVIOUS -> MediaPreviousTrack
        _ => None,
    };
    Some(AuxControlKey {
        vk,
        down,
        repeat: data1 & 1 != 0,
    })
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

/// Failure message for one `osascript` window-operation run, or
/// `None` when it succeeded. `status` is `(success, display)` of
/// the exit status, `None` when the run did not finish (spawn
/// failure or the bounded wait killed it). The caption the
/// command targeted is named (like the Windows/Linux refusal
/// warnings) so the user can tell which window the macro failed
/// on; the first non-empty stderr line is appended — it carries
/// the actionable part (automation-permission denial, missing
/// process/window) that the bare exit status hides. Pure so the
/// wording is testable off macOS; the caller queues it as a
/// one-time backend warning.
pub fn apple_script_failure_message(
    what: &str,
    caption: Option<&str>,
    status: Option<(bool, &str)>,
    stderr: &[u8],
) -> Option<String> {
    let subject = match caption {
        Some(caption) => format!("{what} {caption:?}"),
        None => what.to_string(),
    };
    match status {
        Some((true, _)) => None,
        Some((false, display)) => {
            let detail = String::from_utf8_lossy(stderr)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_string);
            Some(match detail {
                Some(detail) => {
                    format!("{subject} failed: osascript exited with {display}: {detail}")
                }
                None => format!("{subject} failed: osascript exited with {display}"),
            })
        }
        None => Some(format!("{subject} failed: osascript did not finish")),
    }
}

/// Which caller a failed window enumeration blocked, so each
/// surface warns once under its own dedup key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowEnumerationUse {
    /// IF WINDOW EXISTS / IN FOCUS and WAIT FOR WINDOW.
    Lookup,
    /// CLOSE/SWITCH/MOVE WINDOW.
    Ops,
    /// The edit-dialog window-picker lists.
    List,
}

/// Warn-once `(key, message)` for a window enumeration that
/// failed outright (no window-server answer), as opposed to a
/// successful enumeration that simply contains no matching
/// title — the latter stays a silent not-found on every
/// backend. Collapsing the two made a broken session look like
/// "window not open": IF WINDOW EXISTS / IN FOCUS reported
/// false forever, WAIT FOR WINDOW (appear) could only end via
/// timeout/stop, and CLOSE/SWITCH/MOVE WINDOW no-opped with no
/// hint. Pure so the wording/keys are testable off macOS.
pub fn window_enumeration_unavailable_warning(
    use_: WindowEnumerationUse,
) -> (&'static str, &'static str) {
    match use_ {
        WindowEnumerationUse::Lookup => (
            "macos-window-lookup-unavailable",
            concat!(
                "window title lookup is unavailable (the window list ",
                "could not be read) — IF WINDOW EXISTS and IF WINDOW ",
                "IN FOCUS always report false and WAIT FOR WINDOW ",
                "(appear) can only end via its timeout or playback stop"
            ),
        ),
        WindowEnumerationUse::Ops => (
            "macos-window-ops-unavailable",
            concat!(
                "window operations are unavailable (the window list ",
                "could not be read) — CLOSE/SWITCH/MOVE WINDOW are ",
                "no-ops until the window list can be read again"
            ),
        ),
        WindowEnumerationUse::List => (
            "macos-window-list-unavailable",
            concat!(
                "the window list is unavailable (it could not be ",
                "read) — window-picker lists stay empty, so type ",
                "the window title by hand"
            ),
        ),
    }
}

/// Warning for a window that matched the caption but carries no
/// owning-application name to script against. That is a found
/// window the command cannot act on, not the silent not-found
/// no-op, so it names the caption like a refused operation.
pub fn window_owner_missing_warning(op: &str, caption: &str) -> String {
    format!("{op} {caption:?} failed: the matched window has no owning application name to act on")
}

/// Failure message for one bounded helper-tool run (the lock
/// command's `CGSession -suspend`), or `None` when it succeeded.
/// `status` is `(success, display)` of the exit status, `None`
/// when the run did not finish (spawn failure — e.g. the tool is
/// absent on this macOS version — or the bounded wait killed it).
/// Pure so the wording is testable off macOS; the caller queues it
/// as a one-time backend warning, since a silently unlocked
/// workstation must not pass as locked.
pub fn tool_failure_message(what: &str, status: Option<(bool, &str)>) -> Option<String> {
    match status {
        Some((true, _)) => None,
        Some((false, display)) => Some(format!("{what} failed: exited with {display}")),
        None => Some(format!("{what} failed: did not finish")),
    }
}

/// Warn-once `(key, message)` for a failed mouse-motion post, or
/// `None` when the event posted. The cursor warp that precedes the
/// post still lands the cursor, so playback semantics are
/// unchanged — but hover/drag motion never reaches the target app,
/// and discarding the result made that degradation silent while
/// the mouse-button and key arms already warn. Pure so the
/// decision is testable off macOS; the caller queues it through
/// the backend-warning queue, whose key dedup keeps a move loop
/// from spamming one warning per step.
pub fn mouse_move_post_warning(posted: bool) -> Option<(&'static str, &'static str)> {
    if posted {
        None
    } else {
        Some((
            "macos-mouse-move-post-failed",
            "Mouse move event could not be posted (event creation \
             failed); hover/drag motion was skipped",
        ))
    }
}

/// Warn-once `(key, message)` for synthetic-input injection
/// without post-event permission, or `None` when permission is
/// granted. Event creation succeeds either way and the OS then
/// silently drops the posted event, so without this check a
/// macro whose Accessibility access was denied (or never
/// granted) plays back doing nothing while every checked arm
/// reports success. One key for the key, mouse-button and
/// mouse-move arms alike: the cause and the remedy are the
/// same, so whichever arm runs first reports it and the rest
/// stay deduplicated instead of spamming one warning per key
/// press. Pure so the decision is testable off macOS; the
/// caller queues it through the backend-warning queue.
pub fn post_event_access_warning(access_granted: bool) -> Option<(&'static str, &'static str)> {
    if access_granted {
        None
    } else {
        Some((
            "macos-post-event-access-denied",
            "Key and mouse events may not be delivered: this app \
             does not have permission to post synthetic input. \
             Grant Accessibility access in System Settings > \
             Privacy & Security > Accessibility, then try again \
             (restart the app if it still does not work)",
        ))
    }
}

/// Checked-injection verdict for one key/mouse-button attempt:
/// the event only counts as landed when it was created/posted
/// AND the process may post synthetic input. A posted event
/// the OS drops for lack of permission must report `false` so
/// the held-input cleanup keeps the registry entry and retries
/// the release instead of believing a still-held key or button
/// was let go. Vacuous arms (unmapped key, no-op code) never
/// reach here — their press could not have landed either, so
/// the caller reports success for them directly.
pub fn injection_checked_result(access_granted: bool, posted: bool) -> bool {
    access_granted && posted
}

/// Warn-once `(key, message)` for a key event that never posted,
/// or `None` when it posted. Two distinct causes must not share
/// one warning kind: an unmapped VK (no keycode and no media-key
/// mapping — the key has no macOS equivalent, so nothing was ever
/// attempted) and a mapped key whose event could not be created
/// (a real injection failure the held-input cleanup retries).
/// Sharing a kind would let a macro sending several unmapped
/// keys exhaust that kind's dialog cap and reduce a later
/// creation failure to log-only, and the conflated wording told
/// the user neither cause. The VK rides in both key and message
/// so each distinct key warns once (dialog-capped per kind)
/// instead of the first failure swallowing every later key, and
/// repeats of the same key in a loop stay deduplicated. A denied
/// post-event permission is a third cause with its own warning
/// ([`post_event_access_warning`]); it is not folded in here.
/// Pure so the decision is testable off macOS; the caller queues
/// it through the backend-warning queue.
pub fn key_post_failure_warning(vk: i32, mapped: bool, posted: bool) -> Option<(String, String)> {
    if posted {
        return None;
    }
    // Negative VKs come from hand-edited files; `0x-1` would be
    // nonsense in the dialog, so name those in decimal.
    let name = if vk >= 0 {
        format!("VK 0x{vk:02X}")
    } else {
        format!("VK {vk}")
    };
    if mapped {
        Some((
            format!("macos-key-post-failed:{vk}"),
            format!(
                "Key event ({name}) could not be posted (event \
                 creation failed); the key was skipped"
            ),
        ))
    } else {
        Some((
            format!("macos-key-unmapped:{vk}"),
            format!(
                "Key event ({name}) was skipped: this key has no \
                 macOS equivalent"
            ),
        ))
    }
}

/// Warn-once `(key, message)` for a failed cursor warp, or
/// `None` when the warp landed. The motion event posted after
/// the warp carries the target point, so hover/drag still
/// report the right place — but the physical cursor stays
/// where it was, and the next mouse-button event posts at the
/// queried (old) position, silently clicking the wrong spot.
/// Pure so the decision is testable off macOS; the caller
/// queues it through the backend-warning queue.
pub fn mouse_warp_warning(warped: bool) -> Option<(&'static str, &'static str)> {
    if warped {
        None
    } else {
        Some((
            "macos-mouse-warp-failed",
            "The cursor could not be moved to the target \
             position; the next click may land at the wrong place",
        ))
    }
}

/// Warn-once `(key, message)` for a CLOSE/SWITCH/MOVE WINDOW title
/// pattern that is invalid as a regular expression in every
/// engine, or `None` otherwise. Such a pattern can never match, so
/// the command no-ops — on this backend that used to happen
/// silently, looking exactly like "window not open" forever. Only
/// the invalid case: a pattern using syntax no engine here can
/// evaluate already gets the command layer's warn-once warning, so
/// warning here too would double-report it. Key and wording match
/// that command-layer warning exactly (pattern only, no command
/// name) so the same pattern via IF/WAIT/CLOSE/SWITCH/MOVE dedups
/// to one warning. Pure so the decision is testable off macOS.
pub fn invalid_window_pattern_warning(
    pattern: &str,
    treat_as_regex: bool,
) -> Option<(String, String)> {
    if !treat_as_regex {
        return None;
    }
    match crate::dotnet_regex::compile_user_regex(pattern, true) {
        crate::dotnet_regex::UserRegex::Invalid(e) => Some((
            format!("unmatchable-window-regex:{pattern}"),
            format!(
                "Window title pattern {pattern:?} is not a valid regular expression ({e}); \
                 treating as no match"
            ),
        )),
        _ => None,
    }
}

/// Capped decode of pasteboard string data (`NSPasteboardTypeString`
/// payloads are UTF-8) for the macOS capped clipboard read. The
/// length is checked before any `String` is built, so an oversize
/// pasteboard is refused from the `NSData` length alone instead of
/// after an `NSString`-to-`String` conversion of the whole text.
/// `Text(None)` is invalid UTF-8 — the caller moves on to the next
/// pasteboard item, like the uncapped reader does when an item
/// yields no string. Pure so the cap decision is testable off
/// macOS; the pasteboard fetch itself stays in `backends/macos`.
pub fn pasteboard_utf8_text_capped(
    data: &[u8],
    max_bytes: usize,
) -> crate::host::ClipboardTextRead {
    use crate::host::ClipboardTextRead;
    if data.len() > max_bytes {
        return ClipboardTextRead::TooLarge;
    }
    match std::str::from_utf8(data) {
        Ok(text) => ClipboardTextRead::Text(Some(text.to_owned())),
        Err(_) => ClipboardTextRead::Text(None),
    }
}

/// Standard tool locations searched after `PATH` itself when
/// resolving a bare-name `OPEN FILE` target (see
/// `macos_resolve_bare_name`): Homebrew on Apple silicon and
/// Intel, MacPorts and the per-user local bin — the locations a
/// GUI launch's minimal inherited `PATH` omits — then the system
/// directories last, so a `PATH` that is empty or stripped of
/// them (a launchd environment nobody curated) still resolves
/// system tools without shadowing the preferred locations above.
/// Pure with the home directory injected so the order is
/// unit-testable off macOS.
pub fn bare_name_bin_dirs(home: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let mut dirs = vec![
        std::path::PathBuf::from("/opt/homebrew/bin"),
        std::path::PathBuf::from("/usr/local/bin"),
        std::path::PathBuf::from("/opt/local/bin"),
    ];
    // A relative home counts as no home (see
    // `settings_store::absolute_base_dir`): joining it would
    // search under the launch cwd.
    if let Some(home) = home.filter(|h| h.is_absolute()) {
        dirs.push(home.join(".local/bin"));
    }
    dirs.extend(
        ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
            .into_iter()
            .map(std::path::PathBuf::from),
    );
    dirs
}

/// Application folders searched last for a bare-name `OPEN FILE`
/// target (`Safari` -> `Safari.app`): the per-user folder first,
/// so a user-installed copy wins over the machine-wide one, then
/// `/Applications`, then the system folder. Each machine-wide
/// folder's `Utilities` subfolder is searched too — that is
/// where the bundled utilities live (`Terminal`,
/// `Activity Monitor`, `Disk Utility` under
/// `/System/Applications/Utilities`), so a bare `Terminal`
/// otherwise resolved nowhere even though the app is installed.
/// Pure with the home directory injected, like
/// [`bare_name_bin_dirs`].
pub fn bare_name_app_dirs(home: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home.filter(|h| h.is_absolute()) {
        dirs.push(home.join("Applications"));
    }
    dirs.extend(
        [
            "/Applications",
            "/Applications/Utilities",
            "/System/Applications",
            "/System/Applications/Utilities",
        ]
        .into_iter()
        .map(std::path::PathBuf::from),
    );
    dirs
}

/// Whether an XNU `p_stat` value (from `kinfo_proc`) names an
/// exited process: only `SZOMB` (5) — a zombie has exited and
/// only its exit status lingers until the parent reaps it, but
/// `KERN_PROC_ALL` still lists it, so counting it as existing
/// makes `WAIT FOR PROCESS ... disappear` hang (timeout 0)
/// whenever the parent never `wait()`s (the Linux `/proc` scan
/// excludes zombies for the same reason). `SIDL`/`SRUN`/
/// `SSLEEP`/`SSTOP` are live — a stopped/traced process still
/// exists — and an unknown state keeps the process: dropping a
/// live one on an unrecognised state is the worse error.
pub fn macos_process_state_is_dead(p_stat: i8) -> bool {
    p_stat == 5 // SZOMB
}

#[cfg(test)]
mod tests {
    use super::*;
    use MouseEventCodes as C;

    #[test]
    fn macos_process_state_dead_only_for_zombie() {
        // XNU `p_stat` values: SIDL/SRUN/SSLEEP/SSTOP are live
        // (a stopped/traced process still exists), SZOMB has
        // exited — only its exit status lingers until the parent
        // reaps it. Counting it as existing makes
        // `WAIT FOR PROCESS ... disappear` hang (timeout 0)
        // whenever the parent never wait()s, like the Linux scan
        // already guards against.
        assert!(macos_process_state_is_dead(5)); // SZOMB
        for live in [1, 2, 3, 4] {
            assert!(!macos_process_state_is_dead(live), "p_stat {live}");
        }
        // Unknown/future states keep the process: dropping a live
        // one on an unrecognised state is the worse error.
        assert!(!macos_process_state_is_dead(0));
        assert!(!macos_process_state_is_dead(6));
        assert!(!macos_process_state_is_dead(-1));
    }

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
        // Stray stored modifier bits do not make the chord
        // unreachable or inflate its specificity: Ctrl+Q with a
        // stray bit still fires on Ctrl+Q and does not shadow
        // the fuller Ctrl+Shift+Q.
        let chords = [(Q, M(0x100 | M::CONTROL.0)), (Q, M::CONTROL | M::SHIFT)];
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL), Some(0));
        assert_eq!(pick_hotkey_match(chords, Q, M::CONTROL | M::SHIFT), Some(1));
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
    fn aux_control_data1_maps_media_keys_down_up_repeat() {
        // Physical media/volume keys arrive as system-defined
        // aux-control events: NX key type in data1's high word,
        // 0xA (down) / 0xB (up) in bits 8-15, repeat in bit 0.
        let data1 = |keytype: i64, state: i64, repeat: i64| (keytype << 16) | (state << 8) | repeat;
        for (keytype, vk) in [
            (0, 0xAF),  // sound up -> VolumeUp
            (1, 0xAE),  // sound down -> VolumeDown
            (7, 0xAD),  // mute -> VolumeMute
            (16, 0xB3), // play -> MediaPlayPause
            (17, 0xB0), // next -> MediaNextTrack
            (18, 0xB1), // previous -> MediaPreviousTrack
        ] {
            assert_eq!(
                parse_aux_control_data1(data1(keytype, 0xA, 0)),
                Some(AuxControlKey {
                    vk: Some(vk),
                    down: true,
                    repeat: false
                }),
                "keytype {keytype} down"
            );
            assert_eq!(
                parse_aux_control_data1(data1(keytype, 0xB, 0)),
                Some(AuxControlKey {
                    vk: Some(vk),
                    down: false,
                    repeat: false
                }),
                "keytype {keytype} up"
            );
            // Held-key auto-repeat: still a down, flagged repeat.
            assert_eq!(
                parse_aux_control_data1(data1(keytype, 0xA, 1)),
                Some(AuxControlKey {
                    vk: Some(vk),
                    down: true,
                    repeat: true
                }),
                "keytype {keytype} repeat"
            );
            // The VK playback injects for this key round-trips.
            assert_eq!(vk_to_nx_keytype(vk), Some(keytype), "vk {vk:#x}");
        }
        // MediaStop has no aux-control equivalent in either direction.
        assert_eq!(vk_to_nx_keytype(0xB2), None);
    }

    #[test]
    fn aux_control_data1_unmapped_and_malformed() {
        let data1 = |keytype: i64, state: i64| (keytype << 16) | (state << 8);
        // Brightness (2/3) and other aux buttons have no VK in the
        // key table: a real button transition, but unmapped — the
        // recorder treats it like an unmapped key, hotkeys pass it.
        for keytype in [2, 3, 14, 21] {
            assert_eq!(
                parse_aux_control_data1(data1(keytype, 0xA)),
                Some(AuxControlKey {
                    vk: None,
                    down: true,
                    repeat: false
                }),
                "keytype {keytype}"
            );
        }
        // A state other than down/up is not a button transition.
        assert_eq!(parse_aux_control_data1(data1(0, 0)), None);
        assert_eq!(parse_aux_control_data1(data1(0, 0xC)), None);
        assert_eq!(parse_aux_control_data1(0), None);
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

    #[test]
    fn tracker_snapshot_rolls_back_a_failed_press() {
        // The host snapshots before noting a transition and
        // restores on post failure: a press that never landed
        // must not leave the button held or anchor chaining.
        let mut t = MacMouseTracker::new();
        let saved = t;
        assert_eq!(t.note_button(C::LeftButtonDown, 0, 0, 0), Some(1));
        assert_eq!(t.move_event().0, MacMoveKind::LeftDragged);
        t = saved;
        assert_eq!(t.move_event(), (MacMoveKind::Moved, 0));
        // A later real press near the failed one's spot/time
        // starts a fresh chain instead of chaining onto it.
        assert_eq!(t.note_button(C::LeftButtonDown, 1, 1, 100), Some(1));
    }

    #[test]
    fn apple_script_failure_message_covers_success_exit_and_timeout() {
        assert_eq!(
            apple_script_failure_message(
                "close window",
                Some("Admin Console"),
                Some((true, "exit status: 0")),
                b""
            ),
            None
        );
        assert_eq!(
            apple_script_failure_message(
                "close window",
                Some("Admin Console"),
                Some((false, "exit status: 1")),
                b"\n  execution error: Not authorized (-1743)\nmore\n",
            )
            .as_deref(),
            Some(
                "close window \"Admin Console\" failed: osascript exited with exit status: 1: \
                 execution error: Not authorized (-1743)"
            )
        );
        // No stderr detail: status alone.
        assert_eq!(
            apple_script_failure_message(
                "move window",
                Some("Doc \"B\""),
                Some((false, "signal: 9")),
                b"  \n"
            )
            .as_deref(),
            Some("move window \"Doc \\\"B\\\"\" failed: osascript exited with signal: 9")
        );
        assert_eq!(
            apple_script_failure_message("switch to window", None, None, b"").as_deref(),
            Some("switch to window failed: osascript did not finish")
        );
    }

    #[test]
    fn window_enumeration_unavailable_is_distinct_from_not_found() {
        // A failed CGWindowList query is not "no such window":
        // lookup, ops and picker each warn once under their own
        // key, while an empty-but-successful enumeration (the
        // not-found case) is represented by the caller not
        // asking for a warning at all.
        let (key, msg) = window_enumeration_unavailable_warning(WindowEnumerationUse::Lookup);
        assert_eq!(key, "macos-window-lookup-unavailable");
        assert!(msg.contains("IF WINDOW EXISTS"), "{msg}");
        assert!(msg.contains("IF WINDOW IN FOCUS"), "{msg}");
        let (key, msg) = window_enumeration_unavailable_warning(WindowEnumerationUse::Ops);
        assert_eq!(key, "macos-window-ops-unavailable");
        assert!(msg.contains("CLOSE/SWITCH/MOVE WINDOW"), "{msg}");
        let (key, msg) = window_enumeration_unavailable_warning(WindowEnumerationUse::List);
        assert_eq!(key, "macos-window-list-unavailable");
        assert!(msg.contains("window-picker"), "{msg}");
    }

    #[test]
    fn found_window_without_owner_warns_naming_caption() {
        // The window matched but has no owner name to script:
        // that is a refusal/unavailable outcome, not the silent
        // not-found no-op.
        let msg = window_owner_missing_warning("close window", "Admin Console");
        assert!(msg.contains("close window"), "{msg}");
        assert!(msg.contains("\"Admin Console\""), "{msg}");
        assert!(msg.contains("no owning application"), "{msg}");
    }

    #[test]
    fn tool_failure_message_covers_success_exit_and_timeout() {
        assert_eq!(
            tool_failure_message("lock workstation", Some((true, "exit status: 0"))),
            None
        );
        assert_eq!(
            tool_failure_message("lock workstation", Some((false, "exit status: 1"))).as_deref(),
            Some("lock workstation failed: exited with exit status: 1")
        );
        assert_eq!(
            tool_failure_message("lock workstation", None).as_deref(),
            Some("lock workstation failed: did not finish")
        );
    }

    #[test]
    fn mouse_move_post_failure_warns_once_by_key() {
        assert_eq!(mouse_move_post_warning(true), None);
        let (key, msg) = mouse_move_post_warning(false).expect("failure warns");
        assert_eq!(key, "macos-mouse-move-post-failed");
        assert!(msg.contains("could not be posted"), "{msg}");
    }

    #[test]
    fn denied_post_event_access_warns_once_by_key() {
        // Without post-event (Accessibility) permission the OS
        // silently drops every posted CGEvent while creation
        // still succeeds, so the checked arms must warn once
        // through the GUI queue instead of reporting success.
        assert_eq!(post_event_access_warning(true), None);
        let (key, msg) = post_event_access_warning(false).expect("denied access warns");
        assert_eq!(key, "macos-post-event-access-denied");
        assert!(msg.contains("may not be delivered"), "{msg}");
        assert!(msg.contains("Accessibility"), "{msg}");
    }

    #[test]
    fn checked_injection_needs_access_and_a_posted_event() {
        assert!(injection_checked_result(true, true));
        // Posted but dropped by the OS for lack of permission:
        // the held-input cleanup must keep the entry and retry.
        assert!(!injection_checked_result(false, true));
        assert!(!injection_checked_result(true, false));
        assert!(!injection_checked_result(false, false));
    }

    #[test]
    fn key_post_failure_warns_per_key_and_cause() {
        // A posted event never warns, mapped or not.
        assert_eq!(key_post_failure_warning(0x41, true, true), None);
        assert_eq!(key_post_failure_warning(0xFF, false, true), None);
        // Unmapped: its own kind, naming the key and the cause.
        let (key, msg) = key_post_failure_warning(0xFF, false, false).expect("unmapped warns");
        assert_eq!(key, "macos-key-unmapped:255");
        assert!(msg.contains("VK 0xFF"), "{msg}");
        assert!(msg.contains("no macOS equivalent"), "{msg}");
        // A different unmapped key is a different warning, not
        // swallowed by the first.
        let (key2, msg2) = key_post_failure_warning(0xFE, false, false).expect("unmapped warns");
        assert_ne!(key, key2);
        assert!(msg2.contains("VK 0xFE"), "{msg2}");
        // Creation failure on a mapped key: a separate kind from
        // unmapped, so neither cause can exhaust the other's
        // dialog cap, and the wording names the real cause.
        let (key3, msg3) = key_post_failure_warning(0x41, true, false).expect("failure warns");
        assert_eq!(key3, "macos-key-post-failed:65");
        assert!(msg3.contains("VK 0x41"), "{msg3}");
        assert!(msg3.contains("event creation failed"), "{msg3}");
        assert_ne!(
            key.split(':').next(),
            key3.split(':').next(),
            "causes must not share a warning kind"
        );
        // Hand-edited negative VKs are named in decimal.
        let (_, msg4) = key_post_failure_warning(-1, false, false).expect("unmapped warns");
        assert!(msg4.contains("VK -1"), "{msg4}");
    }

    #[test]
    fn mouse_warp_failure_warns_once_by_key() {
        assert_eq!(mouse_warp_warning(true), None);
        let (key, msg) = mouse_warp_warning(false).expect("warp failure warns");
        assert_eq!(key, "macos-mouse-warp-failed");
        assert!(msg.contains("could not be moved"), "{msg}");
    }

    #[test]
    fn invalid_window_pattern_warns_per_pattern() {
        // Invalid in every engine: warn, keyed and worded exactly
        // like the command layer's unmatchable-pattern warning so
        // CLOSE/SWITCH/MOVE (and IF/WAIT) sharing one pattern dedup
        // to a single warning in the gate.
        let (key, msg) = invalid_window_pattern_warning("([", true).expect("invalid warns");
        assert_eq!(key, "unmatchable-window-regex:([");
        assert!(
            msg.starts_with("Window title pattern \"([\" is not a valid"),
            "{msg}"
        );
        assert!(msg.contains("treating as no match"), "{msg}");
        // A different pattern is a different warning.
        let (key2, _) = invalid_window_pattern_warning(")*", true).expect("invalid warns");
        assert_ne!(key, key2);
        // Valid pattern and the non-regex arm stay silent.
        assert_eq!(invalid_window_pattern_warning("note.*", true), None);
        assert_eq!(invalid_window_pattern_warning("([", false), None);
        // Unsupported-syntax patterns stay silent here: the command
        // layer already warns for those.
        assert_eq!(
            invalid_window_pattern_warning("(?(a|b)c|d)Notepad", true),
            None
        );
    }

    #[test]
    fn pasteboard_utf8_text_capped_checks_length_before_decode() {
        use crate::host::ClipboardTextRead;
        // Exactly at the cap decodes (BOM included: it is payload
        // at this layer, the paste caller strips it).
        assert_eq!(
            pasteboard_utf8_text_capped("\u{feff}hi".as_bytes(), 5),
            ClipboardTextRead::Text(Some("\u{feff}hi".to_owned()))
        );
        assert_eq!(
            pasteboard_utf8_text_capped(b"hello", 5),
            ClipboardTextRead::Text(Some("hello".to_owned()))
        );
        // One byte past the cap is refused by length, even when
        // the bytes are also invalid UTF-8.
        assert_eq!(
            pasteboard_utf8_text_capped(b"hello!", 5),
            ClipboardTextRead::TooLarge
        );
        assert_eq!(
            pasteboard_utf8_text_capped(&[0xff; 6], 5),
            ClipboardTextRead::TooLarge
        );
        // Invalid UTF-8 within the cap is "no string on this
        // item", not a refusal.
        assert_eq!(
            pasteboard_utf8_text_capped(&[0xff, 0xfe], 5),
            ClipboardTextRead::Text(None)
        );
        assert_eq!(
            pasteboard_utf8_text_capped(b"", 0),
            ClipboardTextRead::Text(Some(String::new()))
        );
    }

    /// Regression: the bare-name `OPEN FILE` search folders
    /// missed the `Utilities` subfolders where the bundled
    /// utilities live, so `OPEN FILE Terminal` resolved nowhere;
    /// the per-user `~/Applications` also lost to `/Applications`
    /// despite the stated user-copy-wins order, and an empty or
    /// stripped `PATH` hid even system tools. Pin the folder
    /// order and resolve through it end to end.
    #[test]
    fn bare_name_search_dirs_cover_utilities_user_apps_and_system_bin() {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};
        let home = Path::new("/home/u");
        assert_eq!(
            bare_name_app_dirs(Some(home)),
            vec![
                PathBuf::from("/home/u/Applications"),
                PathBuf::from("/Applications"),
                PathBuf::from("/Applications/Utilities"),
                PathBuf::from("/System/Applications"),
                PathBuf::from("/System/Applications/Utilities"),
            ]
        );
        assert_eq!(
            bare_name_app_dirs(None).first().map(PathBuf::as_path),
            Some(Path::new("/Applications"))
        );
        // A relative `HOME` counts as no home: joining it would
        // search for tools/apps under the launch cwd instead.
        for rel in [Path::new("relative/home"), Path::new("."), Path::new("")] {
            assert_eq!(bare_name_app_dirs(Some(rel)), bare_name_app_dirs(None));
            assert_eq!(bare_name_bin_dirs(Some(rel)), bare_name_bin_dirs(None));
        }
        assert_eq!(
            bare_name_bin_dirs(Some(home)),
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/opt/local/bin"),
                PathBuf::from("/home/u/.local/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/usr/sbin"),
                PathBuf::from("/sbin"),
            ]
        );

        let resolve = |path: &str, path_var: Option<&str>, existing: &[&str]| {
            let existing: HashSet<PathBuf> = existing.iter().map(PathBuf::from).collect();
            crate::backends::macos_resolve_bare_name(
                path,
                Path::new("/work"),
                path_var.map(std::ffi::OsStr::new),
                &bare_name_bin_dirs(Some(home)),
                &bare_name_app_dirs(Some(home)),
                &|p| existing.contains(p),
                &|p| existing.contains(p),
                &|dir| {
                    existing
                        .iter()
                        .filter(|p| p.parent() == Some(dir))
                        .filter_map(|p| p.file_name().map(std::ffi::OsStr::to_os_string))
                        .collect()
                },
            )
        };
        // A bundled utility resolves from its Utilities folder,
        // with a space in the name and with the suffix spelled.
        assert_eq!(
            resolve(
                "Terminal",
                Some("/usr/bin"),
                &["/System/Applications/Utilities/Terminal.app"]
            )
            .as_deref(),
            Some("/System/Applications/Utilities/Terminal.app")
        );
        assert_eq!(
            resolve(
                "Activity Monitor.app",
                Some("/usr/bin"),
                &["/System/Applications/Utilities/Activity Monitor.app"]
            )
            .as_deref(),
            Some("/System/Applications/Utilities/Activity Monitor.app")
        );
        // The per-user copy wins over the machine-wide one.
        assert_eq!(
            resolve(
                "Foo",
                Some("/usr/bin"),
                &["/home/u/Applications/Foo.app", "/Applications/Foo.app"]
            )
            .as_deref(),
            Some("/home/u/Applications/Foo.app")
        );
        // An empty PATH still resolves a system tool, and the
        // preferred locations still win over the system ones.
        assert_eq!(
            resolve("python3", Some(""), &["/usr/bin/python3"]).as_deref(),
            Some("/usr/bin/python3")
        );
        assert_eq!(
            resolve(
                "python3",
                None,
                &["/usr/bin/python3", "/opt/homebrew/bin/python3"]
            )
            .as_deref(),
            Some("/opt/homebrew/bin/python3")
        );
    }
}
