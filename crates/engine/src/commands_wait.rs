//! Ports of the REPEAT command and the WAIT family:
//! `RepeatCommand` + `WaitForUserCommand` and
//! `WaitForWindowCommand` + `WaitForProcessCommand` + `WaitForCursorCommand`
//!. `EndRepeatCommand` lives in `commands::flow`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rand::Rng;

use crate::command::{
    caption_nul_can_never_match, escape_title_middle_field, middle_field_needs_sacrificial_tail,
    pause_execution, window_caption_is_blank, CommandContext, CommandKind, ItemColor, MacroCommand,
    RepeatState,
};
use crate::host::{PlatformHost, PlaybackHost};
use crate::primitives::keys_representation;
use crate::primitives::{
    canonical_hotkey_vk, culture_ends_with, is_armable_hotkey_vk, utf16_units_prefix_len,
    HotkeyModifiers,
};

/// Port of `RepeatCommand`. Runtime loop state lives in `RepeatState` on
/// `CommandContext::repeaters` (the specified keeps it on the command object).
pub struct RepeatCommand {
    /// `RepeatCount` — the fixed count, or 0 while a dynamic mode is active
    /// (the mode setters zero it, like the specified property setters).
    pub repeat_count: i64,
    prompt_number_repeats: bool,
    clipboard_number_repeats: bool,
    /// `PromptText` — written RAW into `to_line` (no escaping); the
    /// loader re-joins an embedded `" : "` by anchoring the random
    /// pair to the last two fields, except a prompt tail mimicking
    /// that pair, which the edit dialog refuses to create.
    pub prompt_text: String,
    random_number_repeats: bool,
    /// `RandomRepeatsUpperLimit` — random count is `rand(0, upper + 1)`
    /// inclusive, i.e. `0..=upper`.
    pub random_repeats_upper_limit: i64,
}

impl Default for RepeatCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl RepeatCommand {
    pub fn new() -> Self {
        Self {
            repeat_count: 0,
            prompt_number_repeats: false,
            clipboard_number_repeats: false,
            prompt_text: "Enter the number of iterations:".to_string(),
            random_number_repeats: false,
            random_repeats_upper_limit: 0,
        }
    }

    pub fn prompt_number_repeats(&self) -> bool {
        self.prompt_number_repeats
    }
    pub fn clipboard_number_repeats(&self) -> bool {
        self.clipboard_number_repeats
    }
    pub fn random_number_repeats(&self) -> bool {
        self.random_number_repeats
    }

    /// `PromptNumberRepeats` setter: setting true zeroes `RepeatCount`.
    pub fn set_prompt_number_repeats(&mut self, value: bool) {
        self.prompt_number_repeats = value;
        if value {
            self.repeat_count = 0;
        }
    }
    /// `ClipboardNumberRepeats` setter.
    pub fn set_clipboard_number_repeats(&mut self, value: bool) {
        self.clipboard_number_repeats = value;
        if value {
            self.repeat_count = 0;
        }
    }
    /// `RandomNumberRepeats` setter.
    pub fn set_random_number_repeats(&mut self, value: bool) {
        self.random_number_repeats = value;
        if value {
            self.repeat_count = 0;
        }
    }
}

impl MacroCommand for RepeatCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // `RepeatersStack.Push(this)` is the FIRST statement of
        // ProcessCommand — before the count is resolved — so a throw in
        // resolution leaves the command on the stack with RepeatCount
        // still at its setter-written value (0 for the dynamic modes).
        // Push first, then write the resolved count into the pushed
        // state — a throw in resolution leaves the phantom entry like
        // the specified (the stack holds the command, count still at its
        // setter-written value).
        //
        // The C# stack holds the COMMAND OBJECT itself, so every entry
        // pushed for the same REPEAT shares `mInternalLoopCounter` and
        // `RepeatCount`. A GOTO back-edge can re-execute REPEAT while an
        // entry is still live (reachable when the repeat has no
        // ENDOREPEAT, so `GotoCommand`'s `num != 0` pop guard doesn't
        // fire) — the new entry must INHERIT the live counter, not
        // start at 0. `EndRepeatCommand`/`GotoCommand`/`ExitLoopCommand`
        // propagate mutations back to same-`command_index` siblings to
        // emulate the sharing.
        // A properly nested stack is sorted by `command_index`, so
        // the sibling lookup is a binary search; scanning the whole
        // stack per REPEAT entry is quadratic in the nesting depth.
        // Any other stack shape keeps the linear search.
        let nested_stack = ctx
            .repeaters
            .last()
            .map(|top| top.nested_prefix)
            .unwrap_or(true);
        let sibling_pos = if nested_stack {
            ctx.repeaters
                .binary_search_by_key(&ctx.index, |r| r.command_index)
                .ok()
        } else {
            None
        };
        let sibling_iteration = if nested_stack {
            sibling_pos.map(|pos| ctx.repeaters[pos].iteration)
        } else {
            ctx.repeaters
                .iter()
                .find(|r| r.command_index == ctx.index)
                .map(|r| r.iteration)
        };
        let iteration = sibling_iteration.unwrap_or(0);
        // The pushed entry keeps the stack properly nested only
        // when it sits strictly inside the current top loop (or the
        // stack is empty) — verified against the precomputed
        // matching ENDREPEATs. Without an index, or on any crossing
        // shape, the flag stays off and consumers use general scans.
        let nested_prefix = match (ctx.structure, ctx.repeaters.last()) {
            (Some(_), None) => true,
            (Some(structure), Some(top)) if top.nested_prefix && top.command_index < ctx.index => {
                match (
                    structure.repeat_end(top.command_index),
                    structure.repeat_end(ctx.index),
                ) {
                    (Some(None), Some(_)) => true,
                    (Some(Some(top_end)), Some(Some(end))) => end < top_end,
                    _ => false,
                }
            }
            _ => false,
        };
        ctx.repeaters.push(RepeatState {
            command_index: ctx.index,
            repeat_count: self.repeat_count,
            iteration,
            nested_prefix,
        });
        // Resolved once per REPEAT execution — mirrors the specified assigning
        // RepeatCount inside ProcessCommand.
        if self.prompt_number_repeats {
            // Entry stop check like MESSAGE BOX / SET CLIPBOARD: a
            // stop landing after the worker's boundary check must
            // not pop a blocking count prompt the user then has to
            // dismiss before the abort takes effect. The stack entry
            // above is still pushed (and mirrored below), so the
            // loop structure stays consistent; the count simply
            // keeps its setter-written value.
            if !ctx.playback.is_stopped() {
                // The integer prompt always opens at Value=1 and the
                // dialog result is ignored — OK-without-edit yields
                // 1, not 0.
                let prompted = ctx.playback.prompt_int(&self.prompt_text, 1) as i64;
                // Re-check after the prompt, like the clipboard
                // arm's re-check after its read: the prompt blocks
                // until dismissed, so a stop can land while it is
                // open and the answer arrive only afterwards.
                // Resolving it then rewrites the count the document
                // displays and saves for a run that was already
                // aborted (the loop body itself never runs — the
                // worker boundary check finishes the run first).
                // The next unstopped run prompts and resolves as
                // before.
                if !ctx.playback.is_stopped() {
                    self.repeat_count = prompted;
                }
            }
        } else if self.clipboard_number_repeats {
            // Entry stop check like the prompt arm above: already
            // stopped, the (potentially blocking) read is skipped
            // entirely and the count keeps its previous value.
            if !ctx.playback.is_stopped() {
                // Capped read: only a counter is wanted, a huge
                // clipboard must not be materialized to fail the
                // parse.
                let parsed = crate::clipboard::clipboard_integer(ctx.host);
                // Re-check after the read, like the IF CLIPBOARD /
                // INCREMENT CLIPBOARD warnings: a stop landing
                // while the read was in flight must not queue the
                // not-an-integer warning (dialoguing the user who
                // just aborted and burning the one-time dedup
                // slot), nor resolve the count the document then
                // displays and saves. The next unstopped run
                // resolves and warns as before.
                if !ctx.playback.is_stopped() {
                    match parsed {
                        crate::clipboard::ClipboardInteger::Value(v) => self.repeat_count = v,
                        skipped => {
                            // Keeping the previous count is the
                            // specified fallback, but silent it
                            // loops 0 (or a stale) times with no
                            // clue: surface it once, naming the
                            // count actually used and without
                            // carrying the clipboard contents. A
                            // failed read is not a non-integer
                            // clipboard (the contents were never
                            // seen), so it warns under its own key.
                            let (key, reason) = match skipped {
                                crate::clipboard::ClipboardInteger::ReadFailed => (
                                    crate::clipboard::WARN_REPEAT_READ_FAILED,
                                    "the clipboard contents could not be read",
                                ),
                                _ => (
                                    crate::clipboard::WARN_REPEAT_NOT_INTEGER,
                                    "the clipboard does not contain an integer",
                                ),
                            };
                            ctx.host.queue_backend_warning(
                                key,
                                format!(
                                    "REPEAT count from clipboard skipped: {reason}, \
                                     so the previous count ({}) was used",
                                    self.repeat_count
                                ),
                            );
                        }
                    }
                }
            }
        } else if self.random_number_repeats && !ctx.playback.is_stopped() {
            // Entry stop check like the prompt/clipboard arms
            // above: already stopped, the invalid-limit error
            // dialog must not pop for the user who just aborted
            // to dismiss, and the draw must not rewrite the count
            // the document then displays and saves. The arm does
            // no waiting, so no re-check is needed; the stack
            // entry above is still pushed (and mirrored below)
            // with the count at its previous value, and the next
            // unstopped run errors/draws as before.
            //
            // `new Random().Next(0, RandomRepeatsUpperLimit + 1)` —
            // `RandomRepeatsUpperLimit` is an `int`, so `upper + 1` is
            // unchecked int math: `upper == i32::MAX` wraps to
            // i32::MIN. `Next(min, max)` throws ArgumentOutOfRangeException
            // only when `minValue > maxValue` — when they are EQUAL it
            // returns `minValue` (documented .NET behaviour, all
            // framework versions). So:
            //   upper == -1  -> Next(0, 0)   -> returns 0 (LEGAL, count 0)
            //   upper <= -2  -> Next(0, <=-1)-> throws (maxValue < minValue)
            //   upper >= i32::MAX -> wraps -> throws; values above i32::MAX
            //     can't exist in C# (`int.Parse` overflows at parse time) —
            //     treat them as the same error rather than letting the i64
            //     field wrap into a multi-billion-iteration range.
            // The draw is `Next(0, upper + 1)` = inclusive `0..=upper`;
            // `upper == -1` collapses to the single value 0 via `.max(0)`.
            let upper = self.random_repeats_upper_limit;
            if upper < -1 || upper >= i32::MAX as i64 {
                ctx.playback.show_message(&format!(
                    "Error executing command '{}':\nparsing \"REPEAT\": random upper limit must be greater than or equal to -1",
                    self.command_name()
                ));
                return None;
            }
            self.repeat_count = rand::rng().random_range(0..=upper.max(0));
        }
        // `RepeatCount` lives on the shared C# command object — the
        // resolved count is visible to EVERY live stack entry pushed for
        // this REPEAT, so mirror it across all of them (not just the
        // top, which may not even be this command's entry after a
        // nested push... it always is here, but the specified semantics are
        // per-command, not per-entry). With no sibling (the normal
        // nested-REPEAT case) only the entry just pushed needs it —
        // scanning the whole stack per REPEAT is quadratic in the
        // nesting depth.
        if let Some(pos) = sibling_pos {
            // Properly nested stack: indices strictly increase, so
            // the sibling found above and the entry just pushed
            // are the only entries for this REPEAT.
            ctx.repeaters[pos].repeat_count = self.repeat_count;
            if let Some(top) = ctx.repeaters.last_mut() {
                top.repeat_count = self.repeat_count;
            }
        } else if sibling_iteration.is_some() {
            for r in ctx.repeaters.iter_mut() {
                if r.command_index == ctx.index {
                    r.repeat_count = self.repeat_count;
                }
            }
        } else if let Some(top) = ctx.repeaters.last_mut() {
            top.repeat_count = self.repeat_count;
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "REPEAT"
    }

    fn describe(&self) -> Vec<String> {
        // `FormatListItemInternal` always shows `RepeatCount`; the mode
        // setters zero it, so dynamic modes display "0" until playback
        // resolves the count (which mutates the same property).
        vec!["REPEAT".to_string(), self.repeat_count.to_string()]
    }

    fn to_line(&self) -> String {
        // Prompt ending in " :" with the default random tail:
        // sacrificial form, or the canonical tail re-splits it
        // and the prompt loses its trailing colon on reload.
        if !self.random_number_repeats
            && self.random_repeats_upper_limit == 0
            && middle_field_needs_sacrificial_tail(&self.prompt_text)
        {
            return format!(
                "REPEAT : {} : {} : {} : {} :",
                self.repeat_count,
                self.prompt_number_repeats as i32,
                self.clipboard_number_repeats as i32,
                self.prompt_text
            );
        }
        format!(
            "REPEAT : {} : {} : {} : {} : {} : {}",
            self.repeat_count,
            self.prompt_number_repeats as i32,
            self.clipboard_number_repeats as i32,
            self.prompt_text,
            self.random_number_repeats as i32,
            self.random_repeats_upper_limit
        )
    }

    fn kind(&self) -> CommandKind {
        CommandKind::Repeat
    }

    // ---- EditRepeatForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Repeat(
            crate::command::RepeatDialogFields {
                repeat_count: self.repeat_count,
                prompt_number_repeats: self.prompt_number_repeats(),
                clipboard_number_repeats: self.clipboard_number_repeats(),
                prompt_text: self.prompt_text.clone(),
                random_number_repeats: self.random_number_repeats(),
                random_repeats_upper_limit: self.random_repeats_upper_limit,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        // C# SaveCommand order: RepeatCount first, then the mode
        // properties — their setters zero RepeatCount when enabled, so a
        // dynamic mode always stores count 0 like the specified behaviour.
        if let crate::command::EditDialogFields::Repeat(f) = fields {
            self.repeat_count = f.repeat_count;
            self.set_prompt_number_repeats(f.prompt_number_repeats);
            self.set_clipboard_number_repeats(f.clipboard_number_repeats);
            self.prompt_text = f.prompt_text.clone();
            self.set_random_number_repeats(f.random_number_repeats);
            self.random_repeats_upper_limit = f.random_repeats_upper_limit;
        }
    }
}

/// `WaitForUserCommand`. `pause_in_milliseconds` is stored abs'd —
/// the parser abses the timeout field at load time, so `to_line`
/// serializes the positive value.
pub struct WaitForUserCommand {
    /// `WaitForAnything` — default true (any input resumes).
    pub wait_for_anything: bool,
    /// `Key` — VK code of the resume hotkey. Default 88 ('X').
    pub key: i32,
    /// `Modifiers` — default Alt|Control.
    pub modifiers: HotkeyModifiers,
    /// `PauseInMilliseconds` — 0 waits forever.
    pub pause_in_milliseconds: i64,
}

impl Default for WaitForUserCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl WaitForUserCommand {
    pub fn new() -> Self {
        Self {
            wait_for_anything: true,
            key: 88, // 'X'
            modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
            pause_in_milliseconds: 0,
        }
    }
}

impl MacroCommand for WaitForUserCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        let return_flow = Arc::new(AtomicBool::new(false));
        let abort_macro = Arc::new(AtomicBool::new(false));

        // Pause is disabled DURING the wait (the playback chords
        // unregister below and `pause()` drops requests while
        // waiting), but a pause landing just before this command
        // starts — a strip click or pause-on-mouse racing the
        // command boundary — leaves playback paused at entry.
        // Freeze before arming the watch/chords, like the other
        // WAIT commands: otherwise the timeout expires behind the
        // "Paused" status and the click that resumes playback is
        // itself consumed as the any-input resume signal. Stop
        // breaks the freeze and the command returns before
        // claiming/arming anything (below).
        // The freeze check alone leaves a race: a pause landing
        // between it and the wait claim (strip click /
        // pause-on-mouse in that window) set `is_paused` underneath
        // the armed wait, because `pause()` only drops requests
        // once the waiting flag is up. The claim is atomic against
        // `pause()`: either the pause lands first and the claim
        // fails — freeze and retry, still before arming — or the
        // claim lands first and the pause is dropped like a click
        // on the disabled button. Each retry re-anchors the
        // deadline, so frozen time never counts toward the timeout.
        let start = loop {
            while ctx.playback.is_paused() && !ctx.playback.is_stopped() {
                ctx.pause(50, 0);
            }
            // Anchor the deadline at command entry (after the entry
            // freeze): arming the watch/chords can block for seconds
            // on a first-use event-tap spawn, and that setup time is
            // part of the wait the user asked for — anchoring after
            // registration made a short timeout last setup + timeout.
            let start = ctx.host.tick_count();
            if ctx.playback.is_stopped() {
                // Stopped before the claim (at entry, or while the
                // freeze ran): nothing is claimed or armed yet, so
                // return without the bracket/arm/tail — claiming
                // unconditionally here flipped the strip to
                // "Waiting for user...", armed the watch/chords and
                // ran the 100 ms resume tail for a wait that never
                // ran, after the user already aborted (the MESSAGE
                // BOX entry-check rule). Returning also ends the
                // paused+stopped spin: the claim can never succeed
                // while the pause flag is still set, so retrying
                // the freeze would loop until some other path
                // happened to clear it. Playback chords stay armed
                // exactly as a plain stop leaves them.
                crate::command::clear_wait_user_pending_unregisters();
                return None;
            }
            if ctx.playback.try_pause_play_wait_for_user() {
                break start;
            }
        };
        // Drop stale deferred unregisters from a panicked previous wait
        // on this worker thread — they must not fire under a new owner.
        crate::command::clear_wait_user_pending_unregisters();

        let mut watch = None;
        // A stop landing after the claim but before arming: arm
        // nothing (the watch spawn can block for seconds and a
        // chord press in that window would act on a stopped run),
        // but still run the resume tail below so the claimed
        // bracket is closed exactly once — the tail drains any
        // deferred unregisters and clears the waiting shadow, and
        // (only when no stop landed) restores the playback
        // chords/status the claim tore down.
        let arm = !ctx.playback.is_stopped();
        if arm && self.wait_for_anything {
            // Through the playback host so the engine can gate the
            // watch while a modal dialog suspends every chord —
            // dialog input must not end the wait.
            watch = ctx.playback.watch_wait_user_input(ctx.host, &return_flow);
            if watch.is_some() {
                // The watch armed: a later failure to watch warns
                // again instead of staying latched for the host's
                // lifetime (consecutive failures still warn once;
                // dialog caps are not refunded).
                ctx.host.forget_backend_warning_key("wait-for-user-watch");
            }
            if watch.is_none() && !ctx.playback.is_stopped() {
                // The host can't watch for input (a macOS event tap
                // that failed to spawn, the headless fallback): no
                // user event can ever resume the wait, so
                // `pause_in_milliseconds == 0` blocks until the engine
                // stops — a silent hang behind the "Waiting for
                // user..." strip. Queue the one-time backend warning
                // (GUI dialog + stderr, deduplicated by the host)
                // instead of stderr alone, which a GUI user never
                // sees; the wait itself is unchanged. The key matches
                // the Linux backend's own watch-failure warning, so a
                // backend that already queued it is not duplicated.
                ctx.host.queue_backend_warning(
                    "wait-for-user-watch",
                    "WAIT FOR USER: this host cannot watch for input — \
                     the wait can only end via its timeout or playback stop; \
                     use the hotkey mode or set a timeout"
                        .to_string(),
                );
            }
        } else if arm {
            // The wait is skipped entirely when the hotkey can't
            // register. An unarmable `key` (unbound, negative, or
            // past the byte range — a hand-edited macro file can
            // carry any int) can never register on some backends,
            // and a backend that accepts any VK would otherwise
            // arm the dead chord and wait forever.
            // A stored resume chord identical to the abort chord
            // (alias spellings of one physical key and stray
            // modifier bits outside Alt|Control|Shift|Win — which
            // every backend drops when arming — included) can
            // still arrive from a hand-edited or older macro file:
            // the edit dialog only rejects creating the conflict.
            // Arming resume first made the abort registration fail
            // as a duplicate, so pressing the chord resumed instead
            // of stopping and no abort chord existed for the whole
            // wait. Give the abort chord the single registration
            // slot and warn once; the wait then ends via that chord
            // (as a stop), its timeout, or playback stop.
            let abort_chord_conflict = is_armable_hotkey_vk(self.key)
                && is_armable_hotkey_vk(ctx.settings.abort_play_key)
                && canonical_hotkey_vk(self.key)
                    == canonical_hotkey_vk(ctx.settings.abort_play_key)
                && self.modifiers.canonical() == ctx.settings.abort_play_key_mod.canonical();
            // Both chords arm through the playback host so the
            // engine tracks the pair: a modal dialog suspending
            // every chord drops them (pressing the chord it is
            // capturing must not end/abort the wait from behind
            // it) and the last resume re-arms them; a wait starting
            // under a suspend parks them instead of arming under
            // the dialog. Resume registers before abort. The abort
            // hotkey registers unconditionally in the
            // non-WaitForAnything branch — even when the resume
            // chord failed to register — except an unarmable abort
            // VK (unbound or corrupt) never registers: same guard
            // as the resume chord, since a backend that accepts
            // any VK would plant a dead abort entry.
            let resume_chord = (!abort_chord_conflict && is_armable_hotkey_vk(self.key))
                .then_some((self.key, self.modifiers));
            let abort_chord = is_armable_hotkey_vk(ctx.settings.abort_play_key)
                .then_some((ctx.settings.abort_play_key, ctx.settings.abort_play_key_mod));
            let (ok, abort_registered) = ctx.playback.register_wait_user_chords(
                ctx.host,
                resume_chord,
                abort_chord,
                &return_flow,
                &abort_macro,
            );
            if !ok && !abort_chord_conflict {
                // C# sets `_returnFlow = true` and FALLS THROUGH to the
                // unregister + PauseExecution(100) + ResumePlayWaitForUser
                // tail — it does not return early.
                return_flow.store(true, Ordering::SeqCst);
            }
            if !abort_chord_conflict {
                // Distinct chords: a later recreated conflict
                // warns again instead of staying latched.
                ctx.host
                    .forget_backend_warning_key("wait-for-user-abort-chord-conflict");
            }
            if abort_registered {
                // The abort chord armed: a later failed
                // registration warns again instead of staying
                // latched (consecutive failures still warn once).
                ctx.host
                    .forget_backend_warning_key("wait-for-user-abort-chord-unavailable");
            }
            if abort_chord_conflict && !ctx.playback.is_stopped() {
                ctx.host.queue_backend_warning(
                    "wait-for-user-abort-chord-conflict",
                    "WAIT FOR USER: the resume hotkey is the same chord as \
                     the abort-playback hotkey, so it was not armed as a \
                     resume key — pressing it stops playback instead; \
                     change one of the two hotkeys"
                        .to_string(),
                );
            }
            if is_armable_hotkey_vk(ctx.settings.abort_play_key)
                && !abort_registered
                && !ctx.playback.is_stopped()
            {
                // The playback abort/pause chords are unarmed for
                // the whole wait, so a failed registration here
                // leaves no abort hotkey at all until the wait
                // ends — say so once instead of leaving the user
                // pressing a dead chord during an unbounded wait.
                ctx.host.queue_backend_warning(
                    "wait-for-user-abort-chord-unavailable",
                    "WAIT FOR USER: the abort-playback hotkey could not \
                     be registered, so it will not stop this wait — \
                     use the playback strip stop button, or set a \
                     timeout on the command"
                        .to_string(),
                );
            }
            // Record the serialized unregisters NOW, not at the
            // tail: the drain still only runs in the resume tail
            // (or the worker's error recovery), so the chords stay
            // armed for the whole wait, but a panic anywhere after
            // registration — arming, the wait loop, the tail's
            // host callback — leaves the recovery a record of
            // exactly which chords to remove before re-arming the
            // playback chords. Only chords that actually
            // registered are recorded: unregistering a chord we
            // failed to register could remove another owner's
            // hotkey (unregister is chord-scoped, not
            // per-instance). Chords parked under a modal suspend
            // report registered and are recorded too; the drain
            // consults the engine's tracking and skips any still
            // parked at the tail. Abort first, then resume,
            // matching the tail's unregister order.
            if abort_registered {
                crate::command::defer_wait_user_unregister(
                    ctx.settings.abort_play_key,
                    ctx.settings.abort_play_key_mod,
                );
            }
            if ok {
                crate::command::defer_wait_user_unregister(self.key, self.modifiers);
            }
        }

        // C# reads `PauseInMilliseconds` raw here — a negative value makes
        // `elapsed < timeout` false immediately (the parser already abs'd
        // file-loaded values; programmatic negatives exit like the specified).
        let timeout = self.pause_in_milliseconds;
        while !return_flow.load(Ordering::SeqCst)
            && (timeout == 0 || ctx.host.tick_count() - start < timeout)
            && !ctx.playback.is_stopped()
        {
            // Cap the pause slice at the remaining timeout (see
            // `wait_loop`) so a 120 ms timeout ends at ~120 ms rather
            // than after two full 100 ms slices.
            let slice = if timeout == 0 {
                100
            } else {
                (timeout - (ctx.host.tick_count() - start)).min(100).max(3)
            };
            ctx.pause(slice as i32, 0);
        }

        // `watch` drops here (RAII stop), like the specified Dispose.
        drop(watch);
        // The wait chords' unregisters were recorded when they
        // registered (above); `PlaybackProxy::resume_play_wait_for_user`
        // below drains them under `hotkey_ops` BEFORE its
        // `PauseExecution(100)` tail, so both chords are dead for
        // the whole tail window and a raw unregister here cannot
        // remove a concurrently re-registered engine chord while
        // its slot still claims it armed.
        // C# tail: `PauseExecution(100)` (the no-host overload — no stop
        // check) THEN `ResumePlayWaitForUser`. Both now live engine-side
        // inside `PlaybackProxy::resume_play_wait_for_user`, which drains
        // the deferred unregisters first so the wait chords are dead for
        // the whole 100 ms window like the specified. For non-proxy
        // `PlaybackHost`s (unit-test mocks only — the engine always
        // wraps commands in `PlaybackProxy`) the tail sleep is skipped.
        ctx.playback.resume_play_wait_for_user();
        if abort_macro.load(Ordering::SeqCst) && !ctx.playback.is_stopped() {
            // The wait's own abort chord is the stop request (it
            // only set flags); when another stop already landed,
            // re-dispatching the host stop path adds nothing.
            ctx.playback.stop_playback();
        }
        None
    }

    fn command_name(&self) -> &'static str {
        "WAIT FOR USER"
    }

    fn describe(&self) -> Vec<String> {
        // C# calls `Hotkey.GetStringRepresentation` directly — no
        // `Empty -> "(none)"` shortcut (unlike `Hotkey.ToString`).
        let hotkey = if self.wait_for_anything {
            "any".to_string()
        } else {
            keys_representation(self.key, self.modifiers)
        };
        vec![
            "WAIT FOR USER".to_string(),
            hotkey,
            self.pause_in_milliseconds.to_string(),
        ]
    }

    fn to_line(&self) -> String {
        format!(
            "WAIT FOR USER : {} : {} : {} : {}",
            self.key, self.modifiers.0, self.wait_for_anything as i32, self.pause_in_milliseconds
        )
    }

    // ---- EditWaitForUserForm dialog accessors (batch 1) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WaitForUser(
            crate::command::WaitForUserDialogFields {
                wait_for_anything: self.wait_for_anything,
                key: self.key,
                modifiers: self.modifiers,
                pause_in_milliseconds: self.pause_in_milliseconds,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WaitForUser(f) = fields {
            self.pause_in_milliseconds = f.pause_in_milliseconds;
            self.wait_for_anything = f.wait_for_anything;
            if !f.wait_for_anything {
                self.key = f.key;
                self.modifiers = f.modifiers;
            }
        }
    }
}

/// Escape a window/process caption for `to_line` — the specified only replaces
/// `" : "` with `" :: "` here (not the full `escape_text` chain).
fn escape_caption(s: &str) -> String {
    s.replace(" : ", " :: ")
}

/// Freeze at command entry while playback is paused.
///
/// Pause only parks the worker at command boundaries, so a pause
/// landing just before a WAIT command starts (a strip click or
/// pause-on-mouse racing the boundary) leaves playback paused at
/// entry. The poll loops freeze once they are running, but the
/// entry side effects that precede them — WAIT FOR WINDOW's
/// blank-caption error and unmatchable-regex warning, WAIT FOR
/// PROCESS's blank-name error and negative-timeout return, WAIT
/// FOR CURSOR's unsupported-host warning and immediate return — used
/// to fire behind the "Paused" status anyway: the warning dialog
/// popped while paused, and on a host without a wait-cursor query
/// the command was consumed entirely instead of freezing like the
/// supported path. Freeze first, like WAIT FOR USER does before
/// arming; stop breaks the freeze, and the callers' stopped guards
/// then keep the entry side effects silent for a wait that never
/// ran.
fn freeze_while_paused_at_entry(ctx: &CommandContext) {
    while ctx.playback.is_paused() && !ctx.playback.is_stopped() {
        ctx.pause(50, 0);
    }
}

/// Shared poll loop for WAIT FOR / WAIT FOR PROCESS: sleep in 500ms slices
/// while the existence check disagrees with the target, the timeout
/// hasn't elapsed and playback isn't stopped.
fn wait_loop(
    host: &dyn PlatformHost,
    playback: &dyn PlaybackHost,
    timeout_ms: i64,
    target: bool,
    mut check: impl FnMut(&dyn PlatformHost) -> bool,
) {
    // Raw `PauseInMilliseconds` like the specified — a negative timeout fails the
    // `elapsed < timeout` test immediately instead of waiting |timeout|.
    let timeout = timeout_ms;
    let mut start = host.tick_count();
    loop {
        if playback.is_stopped() {
            return;
        }
        // A negative timeout exits at once, before the freeze and
        // before any poll (the specified `elapsed < timeout` test
        // fails on entry); it is the only expiry that outranks the
        // pause freeze below.
        if timeout < 0 {
            return;
        }
        if playback.is_paused() {
            // Freeze while paused: the worker only parks at command
            // boundaries, so without this the deadline kept running
            // (and the condition kept being polled/consumed) behind
            // the "Paused" status — an unbounded wait could never
            // actually be paused, and a timed wait resumed already
            // expired. Shift `start` by the paused span so only
            // unpaused time counts toward the timeout; resume with
            // a live worker just clears the flag, so the wait picks
            // up where it froze. Stop still breaks the freeze via
            // the check above / `pause_execution`'s stop slices.
            // The freeze outranks expiry: the final sleep chunk ends
            // exactly at the deadline, so a pause landing inside it
            // is only noticed here, already past the deadline —
            // expiring first would end the wait behind the "Paused"
            // status instead of freezing it.
            let pause_start = host.tick_count();
            pause_execution(50, 0, Some(playback));
            start = start.saturating_add(host.tick_count() - pause_start);
            continue;
        }
        // Poll before expiry, so the deadline itself gets a final
        // check: with the slice capped at the remaining timeout, a
        // timeout under the 500 ms poll interval otherwise polled
        // only at entry and slept the rest, never observing a
        // condition that turned true during the sleep (including
        // one that turned true during a pause ending past the
        // deadline, above).
        let matched = check(host) == target;
        if playback.is_paused() && !playback.is_stopped() {
            // A pause landing while the poll blocked (enumeration,
            // a regex step budget) is only noticed here, possibly
            // already past the deadline: freeze like the sleep
            // path instead of expiring — or consuming a match —
            // behind the "Paused" status. The loop top shifts
            // `start` by the frozen span and re-polls on resume.
            continue;
        }
        if matched {
            return;
        }
        if timeout != 0 && host.tick_count() - start >= timeout {
            return;
        }
        // Cap the poll slice at the remaining timeout so a short
        // timeout (e.g. 100 ms) ends on time instead of after a full
        // 500 ms slice. `max(3)` keeps `pause_execution` sleeping
        // (it returns immediately at <= 2 ms, which would busy-spin
        // for the last 1-2 ms); overshoot is then at most ~2 ms.
        let slice = if timeout == 0 {
            500
        } else {
            (timeout - (host.tick_count() - start)).min(500).max(3)
        };
        // Sleep the poll slice in <=50 ms chunks (without
        // re-polling the condition) so a pause landing mid-slice
        // freezes the deadline promptly instead of only being
        // noticed after the slice — by which time a short timeout
        // has already expired. `pause_execution` already returns
        // early on stop; the chunk loop adds the pause check.
        let mut remaining = slice;
        while remaining > 0 && !playback.is_paused() && !playback.is_stopped() {
            let step = remaining.min(50);
            pause_execution(step as i32, 0, Some(playback));
            remaining -= step;
        }
    }
}

/// Port of `WaitForWindowCommand` (`WAIT FOR : ...`). `command_name` stays
/// "WAIT FOR WINDOW" like the specified, but `to_line` writes the `WAIT FOR` token.
pub struct WaitForWindowCommand {
    pub window_caption: String,
    /// `Exists` — wait for appear (true) or disappear (false). Default true.
    pub exists: bool,
    /// `PauseInMilliseconds` — stored `Math.Abs`'d (the specified parser abses at load).
    pub pause_in_milliseconds: i64,
    pub treat_as_regex: bool,
}

impl Default for WaitForWindowCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl WaitForWindowCommand {
    pub fn new() -> Self {
        Self {
            window_caption: String::new(),
            exists: true,
            pause_in_milliseconds: 0,
            treat_as_regex: false,
        }
    }
}

impl MacroCommand for WaitForWindowCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        freeze_while_paused_at_entry(ctx);
        // Blank caption: invalid in the edit dialog, reachable
        // from a hand-edited file. The blank pattern matches an
        // arbitrary titled window, so appear mode would return
        // at once and disappear mode would wait for every window
        // to close (forever at timeout 0). Fail clearly before
        // polling; a stop already set stays silent, like the
        // warning gate below.
        if wait_window_caption_is_blank(&self.window_caption) {
            if ctx.playback.is_stopped() {
                return None;
            }
            panic!("WAIT FOR WINDOW: window caption is empty");
        }
        // A caption whose literal NUL can never match (hand-
        // edited file; the dialog rejects it) names no real
        // title either: appear mode would wait out the full
        // timeout — forever at 0 — and disappear mode would
        // return at once. Fail clearly before polling, like the
        // blank caption above. A regex that can match
        // without the NUL polls normally.
        if caption_nul_can_never_match(&self.window_caption, self.treat_as_regex) {
            if ctx.playback.is_stopped() {
                return None;
            }
            panic!("WAIT FOR WINDOW: window caption contains a NUL character");
        }
        // An invalid / .NET-only regex makes every backend poll
        // silent-false: appear mode then waits out the full timeout
        // (forever at timeout 0) and disappear mode returns
        // instantly, both indistinguishable from a real result.
        // Warn once before the loop (never per poll), queued for
        // the GUI like IF WINDOW EXISTS; the wait behaviour itself
        // keeps the specified silent-false parity.
        if self.treat_as_regex && !ctx.playback.is_stopped() {
            // Not when already stopped: the wait never polls, so
            // the warning would surface after the user aborted
            // for a wait that never ran (WAIT FOR CURSOR guards
            // its warning the same way). The gate is not claimed,
            // so a later run that really waits still warns.
            crate::commands_if::warn_unmatchable_window_regex(Some(ctx.host), &self.window_caption);
        }
        let caption = self.window_caption.clone();
        let regex = self.treat_as_regex;
        let playback = &*ctx.playback;
        wait_loop(
            ctx.host,
            playback,
            self.pause_in_milliseconds,
            self.exists,
            // Stoppable form: a stop landing during a poll's
            // enumeration suppresses the backend warning instead
            // of queueing it for the aborted wait.
            move |h| {
                h.window_exists_for_playback_stoppable(&caption, regex, &|| playback.is_stopped())
            },
        );
        None
    }

    fn command_name(&self) -> &'static str {
        "WAIT FOR WINDOW"
    }

    fn describe(&self) -> Vec<String> {
        vec![
            "WAIT FOR WINDOW".to_string(),
            self.window_caption.clone(),
            if self.exists { "appear" } else { "disappear" }.to_string(),
        ]
    }

    fn to_line(&self) -> String {
        let caption = escape_caption(&self.window_caption);
        // Caption ending in `" :"` at the default tail (appear,
        // timeout 0, regex off): sacrificial form, or the
        // canonical tail re-splits it on reload — the caption
        // loses its trailing colon and `appear` shifts into the
        // mode field as a non-`"appear"` value, flipping the
        // wait to disappear against a different window.
        if self.exists
            && self.pause_in_milliseconds == 0
            && !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&caption)
            && crate::mcr::unescape_title(&caption) == self.window_caption
        {
            return format!("WAIT FOR : {caption} :");
        }
        let line = |caption: &str| {
            format!(
                "WAIT FOR : {} : {} : {} : {}",
                caption,
                if self.exists { "appear" } else { "disappear" },
                self.pause_in_milliseconds,
                self.treat_as_regex as i32
            )
        };
        let expected = crate::command::WaitForWindowDialogFields {
            window_caption: self.window_caption.clone(),
            exists: self.exists,
            // The loader abs-es the timeout field.
            pause_in_milliseconds: self.pause_in_milliseconds.saturating_abs(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.window_caption, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::WaitForWindow(f)) if f == expected
                    )
            })
        });
        line(&caption)
    }

    // ---- EditWaitForWindowForm dialog accessors (batch 1) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WaitForWindow(
            crate::command::WaitForWindowDialogFields {
                window_caption: self.window_caption.clone(),
                exists: self.exists,
                pause_in_milliseconds: self.pause_in_milliseconds,
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WaitForWindow(f) = fields {
            self.window_caption = f.window_caption.clone();
            self.exists = f.exists;
            self.pause_in_milliseconds = f.pause_in_milliseconds;
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

/// Whether a WAIT target names nothing: empty, or only whitespace
/// and collation-ignorable chars (soft hyphen, zero-width space —
/// paste artefacts `trim` does not remove). Such a caption/name is
/// invisible in the command list and no real window title or
/// process name contains it, so an appear wait would hang for the
/// full timeout (forever at 0) and a disappear wait would return
/// at once, both indistinguishable from a real result.
fn is_blank_wait_target(s: &str) -> bool {
    window_caption_is_blank(s)
}

/// Whether a WAIT FOR WINDOW caption names nothing (see
/// [`is_blank_wait_target`]). Shared by playback and the edit
/// dialog so a caption the dialog accepts never errors at
/// playback: an ignorable-only caption the dialog's old trim
/// check let through is rejected at edit time instead.
pub fn wait_window_caption_is_blank(caption: &str) -> bool {
    is_blank_wait_target(caption)
}

/// Whether a WAIT FOR PROCESS name names nothing: blank (see
/// [`is_blank_wait_target`]), or only blank around the trailing
/// ".exe" the matcher strips before matching (so ".exe" alone
/// strips to the empty pattern, which matches every running
/// process). The strip mirrors the matcher's exactly —
/// culture-sensitive ends-with (ignorables inside/after the
/// suffix are skipped) cutting the last four UTF-16 units — so
/// ".e\u{AD}xe" and ".exe\u{AD}" are caught too: both strip to a
/// lone ".", match-all as a regex and any dotted process as a
/// wildcard, as does "..exe". Shared by playback and the edit
/// dialog so a name the dialog accepts never errors at playback.
pub fn wait_process_name_is_blank(name: &str) -> bool {
    if culture_ends_with(&name.to_lowercase(), ".exe") {
        let total_units: usize = name.chars().map(char::len_utf16).sum();
        let keep = utf16_units_prefix_len(name, total_units.saturating_sub(4));
        let stripped = &name[..keep];
        stripped == "." || is_blank_wait_target(stripped)
    } else {
        is_blank_wait_target(name)
    }
}

/// Port of `WaitForProcessCommand` (`WAIT FOR PROCESS : ...`).
pub struct WaitForProcessCommand {
    pub process_name: String,
    /// `Exists` — wait for appear (true) or disappear (false). Default true.
    pub exists: bool,
    /// `PauseInMilliseconds` — stored `Math.Abs`'d (the specified parser abses at load).
    pub pause_in_milliseconds: i64,
    pub treat_as_regex: bool,
}

impl Default for WaitForProcessCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl WaitForProcessCommand {
    pub fn new() -> Self {
        Self {
            process_name: String::new(),
            exists: true,
            pause_in_milliseconds: 0,
            treat_as_regex: false,
        }
    }
}

impl MacroCommand for WaitForProcessCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        freeze_while_paused_at_entry(ctx);
        // Blank name: invalid in the edit dialog, reachable from a
        // hand-edited file (and ".exe" alone, which the matcher
        // strips to the empty pattern). The empty pattern matches
        // every running process, so appear mode would return at
        // once and disappear mode would wait for every process to
        // exit (forever at timeout 0); a spaces-only name matches
        // only names containing spaces, so appear can likewise
        // hang unexplained. Fail clearly before polling, like
        // WAIT FOR WINDOW; a stop already set stays silent.
        if wait_process_name_is_blank(&self.process_name) {
            if ctx.playback.is_stopped() {
                return None;
            }
            panic!("WAIT FOR PROCESS: process name is empty");
        }
        // A name whose literal NUL can never match (hand-edited
        // file; the dialog rejects it) names no real process
        // either: appear mode would wait out the full timeout —
        // forever at 0 — and disappear mode would return at
        // once. Fail clearly before polling, like the blank name
        // above. A regex that can match without the NUL polls
        // normally.
        if caption_nul_can_never_match(&self.process_name, self.treat_as_regex) {
            if ctx.playback.is_stopped() {
                return None;
            }
            panic!("WAIT FOR PROCESS: process name contains a NUL character");
        }
        // C# calls `IfProcessExistsCommand.FindProcessByName(ProcessName,
        // TreatAsRegex)` directly — the shared matcher strips ONE
        // trailing ".exe" itself for every pass, so the RAW name goes
        // through unchanged in both modes (pre-stripping here would
        // double-strip "foo.exe.exe" and diverge in regex mode).
        let name = self.process_name.clone();
        let regex = self.treat_as_regex;
        let playback = &*ctx.playback;
        wait_loop(
            ctx.host,
            playback,
            self.pause_in_milliseconds,
            self.exists,
            // Stoppable form: a stop landing during a poll's
            // enumeration suppresses the backend regex warning
            // instead of queueing it for the aborted wait, like
            // WAIT FOR WINDOW above.
            move |h| h.process_exists_stoppable(&name, regex, &|| playback.is_stopped()),
        );
        None
    }

    fn command_name(&self) -> &'static str {
        "WAIT FOR PROCESS"
    }

    fn describe(&self) -> Vec<String> {
        vec!["WAIT FOR PROCESS".to_string(), self.process_name.clone()]
    }

    fn to_line(&self) -> String {
        let name = escape_caption(&self.process_name);
        // Name ending in `" :"` at the default tail: sacrificial
        // form, like WAIT FOR WINDOW above.
        if self.exists
            && self.pause_in_milliseconds == 0
            && !self.treat_as_regex
            && middle_field_needs_sacrificial_tail(&name)
            && crate::mcr::unescape_title(&name) == self.process_name
        {
            return format!("WAIT FOR PROCESS : {name} :");
        }
        let line = |caption: &str| {
            format!(
                "WAIT FOR PROCESS : {} : {} : {} : {}",
                caption,
                if self.exists { "appear" } else { "disappear" },
                self.pause_in_milliseconds,
                self.treat_as_regex as i32
            )
        };
        let expected = crate::command::WaitForProcessDialogFields {
            process_name: self.process_name.clone(),
            exists: self.exists,
            // The loader abs-es the timeout field.
            pause_in_milliseconds: self.pause_in_milliseconds.saturating_abs(),
            treat_as_regex: self.treat_as_regex,
        };
        let caption = escape_title_middle_field(&self.process_name, |candidate| {
            crate::mcr::parse_commands(&line(candidate)).is_ok_and(|cmds| {
                cmds.len() == 1
                    && matches!(
                        cmds[0]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .edit_dialog_fields(),
                        Some(crate::command::EditDialogFields::WaitForProcess(f)) if f == expected
                    )
            })
        });
        line(&caption)
    }

    // ---- EditWaitProcessForm dialog accessors (batch 1) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::WaitForProcess(
            crate::command::WaitForProcessDialogFields {
                process_name: self.process_name.clone(),
                exists: self.exists,
                pause_in_milliseconds: self.pause_in_milliseconds,
                treat_as_regex: self.treat_as_regex,
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::WaitForProcess(f) = fields {
            self.process_name = f.process_name.clone();
            self.exists = f.exists;
            self.pause_in_milliseconds = f.pause_in_milliseconds;
            self.treat_as_regex = f.treat_as_regex;
        }
    }
}

/// Port of `WaitForCursorCommand` — non-editable marker, Red row.
#[derive(Default)]
pub struct WaitForCursorCommand;

impl WaitForCursorCommand {
    pub fn new() -> Self {
        Self
    }
}

impl MacroCommand for WaitForCursorCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        freeze_while_paused_at_entry(ctx);
        if !ctx.playback.is_stopped() && ctx.host.wait_cursor_supported() {
            // The query works: a later loss of it warns again
            // instead of staying latched for the host's lifetime.
            ctx.host
                .forget_backend_warning_key("wait-cursor-unsupported");
        }
        if !ctx.playback.is_stopped() && !ctx.host.wait_cursor_supported() {
            // The host has no wait-cursor query (macOS, Wayland-native,
            // headless): `is_wait_cursor` reads false forever, so the
            // loop below would return on its first poll and the macro
            // would race ahead while the target app is still busy —
            // a silent no-op indistinguishable from "cursor already
            // idle". Queue the one-time backend warning (GUI dialog
            // + stderr, deduplicated by the host for its lifetime)
            // like WAIT FOR USER on a host that cannot watch input —
            // stderr alone is invisible in the GUI app, which is
            // where this degradation bites (macOS, Wayland-native);
            // the wait itself stays a no-op rather than hanging on a
            // signal that cannot fire.
            ctx.host.queue_backend_warning(
                "wait-cursor-unsupported",
                "WAIT FOR CURSOR: this host cannot query the wait cursor — \
                 the command is a no-op here; use WAIT FOR WINDOW or a DELAY instead"
                    .to_string(),
            );
            return None;
        }
        loop {
            if ctx.playback.is_stopped() {
                return None;
            }
            if ctx.playback.is_paused() {
                // Freeze like `wait_loop`: don't consume the cursor
                // condition behind the "Paused" status. Stop breaks
                // the freeze via the check above / `ctx.pause`'s
                // stop slices.
                ctx.pause(50, 0);
                continue;
            }
            let idle = !ctx.host.is_wait_cursor();
            if ctx.playback.is_paused() && !ctx.playback.is_stopped() {
                // A pause landing while the query ran: freeze at
                // the loop top instead of completing the wait
                // behind the "Paused" status, like `wait_loop`.
                continue;
            }
            if idle {
                return None;
            }
            // <=50 ms chunks like `wait_loop`, so a pause landing
            // mid-slice freezes promptly instead of after 500 ms.
            let mut remaining = 500;
            while remaining > 0 && !ctx.playback.is_paused() && !ctx.playback.is_stopped() {
                let step = remaining.min(50);
                ctx.pause(step, 0);
                remaining -= step;
            }
        }
    }

    fn command_name(&self) -> &'static str {
        "WAIT FOR CURSOR"
    }

    fn to_line(&self) -> String {
        "WAIT FOR CURSOR".to_string()
    }

    fn item_color(&self) -> ItemColor {
        ItemColor::Red
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{probe, SharedCommand};
    use crate::host::InputWatch;
    use crate::settings::Settings;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// `PlatformHost` methods take `&self` — counters/logs live behind
    /// atomics/`Mutex`.
    struct MockHost {
        clipboard: Mutex<Option<String>>,
        window_exists_result: bool,
        window_exists_calls: AtomicUsize,
        /// Report the window as existing once the poll count passes
        /// this — models a window appearing between two polls.
        /// `usize::MAX` (the default) never flips.
        window_exists_after_calls: AtomicUsize,
        last_window_regex: AtomicBool,
        process_exists_result: bool,
        last_process_name: Mutex<String>,
        last_process_regex: AtomicBool,
        wait_cursor_remaining: AtomicUsize,
        wait_cursor_supported: AtomicBool,
        watch_any_input_calls: AtomicUsize,
        registered: Mutex<Vec<(i32, HotkeyModifiers)>>,
        unregistered: Mutex<Vec<(i32, HotkeyModifiers)>>,
        register_result: bool,
        /// VK codes whose registration fails while others succeed.
        register_fail_vks: Vec<i32>,
        /// Artificial registration latency (a first-use event-tap
        /// spawn can block for seconds on some backends).
        register_delay_ms: u64,
        /// VK codes whose `on_press` fires synchronously on registration.
        fire_on_register: Vec<i32>,
        /// Synthetic input schedule (ms offsets from watch creation) for
        /// the polling `watch_any_input` double — see [`PollEvent`].
        /// Empty keeps the legacy fire-immediately behavior.
        poll_events: Mutex<Vec<(u64, PollEvent)>>,
        /// Set when the watch's `on_input` callback actually ran — lets a
        /// test prove a missed input never reached the command.
        watch_fired: Arc<AtomicBool>,
        /// `watch_any_input` returns `None` (host cannot watch).
        watch_unavailable: AtomicBool,
        /// `(key, message)` pairs queued via `queue_backend_warning`,
        /// deduplicated by key like the real GUI backends.
        backend_warnings: Mutex<Vec<(String, String)>>,
        warning_gate: Mutex<crate::host::WarningGate>,
        /// When set, a clipboard text read flips this stop flag
        /// before answering — an abort landing while the read is
        /// in flight.
        stop_on_clipboard_read: Mutex<Option<Arc<AtomicBool>>>,
        clipboard_reads: AtomicUsize,
        /// When set, a process poll flips this stop flag before
        /// matching — an abort landing while enumeration is in
        /// flight, before the regex warning would queue.
        stop_on_process_poll: Mutex<Option<Arc<AtomicBool>>>,
        /// Run the real warned matcher (against a fixed "chrome"
        /// process) in the stoppable poll instead of returning
        /// `process_exists_result`, so an unevaluatable pattern
        /// queues its real warn-once warning through the gated
        /// sink, like the GUI backends.
        process_regex_warning: AtomicBool,
        /// When set, the first window poll sleeps
        /// `window_poll_delay_ms` (a slow enumeration / regex
        /// step budget) and flips this pause flag before
        /// answering — a pause landing while the poll is in
        /// flight.
        pause_on_window_poll: Mutex<Option<Arc<AtomicBool>>>,
        window_poll_delay_ms: u64,
        /// When set, the first wait-cursor query flips this pause
        /// flag before answering.
        pause_on_cursor_poll: Mutex<Option<Arc<AtomicBool>>>,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                clipboard: Mutex::new(None),
                window_exists_result: false,
                window_exists_calls: AtomicUsize::new(0),
                window_exists_after_calls: AtomicUsize::new(usize::MAX),
                last_window_regex: AtomicBool::new(false),
                process_exists_result: false,
                last_process_name: Mutex::new(String::new()),
                last_process_regex: AtomicBool::new(false),
                wait_cursor_remaining: AtomicUsize::new(0),
                wait_cursor_supported: AtomicBool::new(true),
                watch_any_input_calls: AtomicUsize::new(0),
                registered: Mutex::new(Vec::new()),
                unregistered: Mutex::new(Vec::new()),
                register_result: true,
                register_fail_vks: Vec::new(),
                register_delay_ms: 0,
                fire_on_register: Vec::new(),
                poll_events: Mutex::new(Vec::new()),
                watch_fired: Arc::new(AtomicBool::new(false)),
                watch_unavailable: AtomicBool::new(false),
                backend_warnings: Mutex::new(Vec::new()),
                warning_gate: Mutex::new(crate::host::WarningGate::default()),
                stop_on_clipboard_read: Mutex::new(None),
                clipboard_reads: AtomicUsize::new(0),
                stop_on_process_poll: Mutex::new(None),
                process_regex_warning: AtomicBool::new(false),
                pause_on_window_poll: Mutex::new(None),
                window_poll_delay_ms: 0,
                pause_on_cursor_poll: Mutex::new(None),
            }
        }
    }

    impl PlatformHost for MockHost {
        fn clipboard_get_text(&self) -> Option<String> {
            self.clipboard_reads.fetch_add(1, Ordering::SeqCst);
            if let Some(flag) = self.stop_on_clipboard_read.lock().unwrap().as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            self.clipboard.lock().unwrap().clone()
        }

        fn try_register_hotkey(
            &self,
            vk: i32,
            mods: HotkeyModifiers,
            mut on_press: Box<dyn FnMut() + Send>,
        ) -> bool {
            if self.register_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.register_delay_ms));
            }
            self.registered.lock().unwrap().push((vk, mods));
            let ok = self.register_result && !self.register_fail_vks.contains(&vk);
            if ok && self.fire_on_register.contains(&vk) {
                on_press();
            }
            ok
        }

        fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
            self.unregistered.lock().unwrap().push((vk, mods));
        }

        fn watch_any_input(
            &self,
            on_input: Box<dyn FnMut() + Send>,
        ) -> Option<Box<dyn InputWatch>> {
            self.watch_any_input_calls.fetch_add(1, Ordering::SeqCst);
            if self.watch_unavailable.load(Ordering::SeqCst) {
                return None;
            }
            let events = std::mem::take(&mut *self.poll_events.lock().unwrap());
            let fired = Arc::clone(&self.watch_fired);
            let mut on_input = on_input;
            if events.is_empty() {
                on_input();
                fired.store(true, Ordering::SeqCst);
                return Some(Box::new(()));
            }
            Some(spawn_sampling_watch(events, move || {
                fired.store(true, Ordering::SeqCst);
                on_input();
            }))
        }

        fn window_exists(&self, _title: &str, treat_as_regex: bool) -> bool {
            let calls = self.window_exists_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if calls == 1 {
                if self.window_poll_delay_ms > 0 {
                    std::thread::sleep(Duration::from_millis(self.window_poll_delay_ms));
                }
                if let Some(flag) = self.pause_on_window_poll.lock().unwrap().as_ref() {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            self.last_window_regex
                .store(treat_as_regex, Ordering::SeqCst);
            self.window_exists_result
                || calls > self.window_exists_after_calls.load(Ordering::SeqCst)
        }

        fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
            *self.last_process_name.lock().unwrap() = name.to_string();
            self.last_process_regex
                .store(treat_as_regex, Ordering::SeqCst);
            self.process_exists_result
        }

        fn process_exists_stoppable(
            &self,
            name: &str,
            treat_as_regex: bool,
            is_stopped: &dyn Fn() -> bool,
        ) -> bool {
            // Mirror the GUI backends: entry gate, then the
            // warn-once regex warning queues only if no stop
            // landed during enumeration/matching.
            if is_stopped() {
                return false;
            }
            *self.last_process_name.lock().unwrap() = name.to_string();
            self.last_process_regex
                .store(treat_as_regex, Ordering::SeqCst);
            if let Some(flag) = self.stop_on_process_poll.lock().unwrap().as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            if self.process_regex_warning.load(Ordering::SeqCst) {
                crate::backends::process_match::process_name_matches_warned(
                    &["chrome".to_string()],
                    name,
                    treat_as_regex,
                    Some(&|key, msg| {
                        if !is_stopped() {
                            self.queue_backend_warning(key, msg);
                        }
                    }),
                )
            } else {
                self.process_exists_result
            }
        }

        fn is_wait_cursor(&self) -> bool {
            if let Some(flag) = self.pause_on_cursor_poll.lock().unwrap().take() {
                flag.store(true, Ordering::SeqCst);
            }
            self.wait_cursor_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        }

        fn wait_cursor_supported(&self) -> bool {
            self.wait_cursor_supported.load(Ordering::SeqCst)
        }

        fn queue_backend_warning(&self, key: &str, msg: String) {
            // Mirror the real backends' gate (dedup + caps), so
            // re-arm behaviour is exercised faithfully.
            let claim = self
                .warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .claim(key, &msg);
            if matches!(claim, crate::host::WarningClaim::Show { .. }) {
                self.backend_warnings
                    .lock()
                    .unwrap()
                    .push((key.to_string(), msg));
            }
        }
        fn forget_backend_warning_key(&self, key: &str) {
            self.warning_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .forget_key(key);
        }
    }

    /// Synthetic physical input for [`spawn_sampling_watch`] — a
    /// `(ms_offset, event)` pair where the offset is measured from the
    /// watch thread's start (self-consistent regardless of spawn lag).
    #[derive(Clone, Copy)]
    enum PollEvent {
        KeyDown(i32),
        KeyUp(i32),
        Cursor(i32, i32),
        /// Scroll wheel. The reference's `WH_MOUSE_LL` hook sees
        /// `WM_MOUSEWHEEL`/`WM_MOUSEHWHEEL`, but
        /// the implemented poll has NO observable for it — no wheel VK and no
        /// cursor move — so it is deliberately invisible here, pinning
        /// the documented blind spot.
        Wheel,
    }

    /// RAII token for [`spawn_sampling_watch`]; dropping stops the poll
    /// thread like the real `AnyInputWatch`.
    struct SamplingWatch {
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for SamplingWatch {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    /// Test double for the Windows `watch_any_input` poll
    /// (`backends/windows/input.rs:1375-1411`): samples synthetic VK-down
    /// state (VK 1..=0xFE, like the real `GetAsyncKeyState` sweep) plus
    /// cursor-position delta every 25 ms and fires `on_input` once on the
    /// first hit. Events are applied lazily — every transition whose
    /// offset has elapsed is drained before the sample, which yields the
    /// same state `GetAsyncKeyState`/`cursor_pos` would read at that
    /// instant. This reproduces BOTH documented blind spots at the
    /// polling-logic level: a press+release entirely inside a 25 ms
    /// sample gap leaves no VK down at any sample, and `Wheel` events
    /// produce no observable at all.
    fn spawn_sampling_watch(
        mut events: Vec<(u64, PollEvent)>,
        on_input: impl FnMut() + Send + 'static,
    ) -> Box<dyn InputWatch> {
        events.sort_by_key(|(t, _)| *t);
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("SamplingWatch".into())
            .spawn(move || {
                let start = Instant::now();
                // vk -> currently-down.
                let mut keys: HashMap<i32, bool> = HashMap::new();
                // `pos` starts `None` = "no cursor event applied yet".
                // `last_pos` likewise — the real poll seeds `last_pos`
                // with the PRE-WATCH cursor position, so the first
                // `Cursor` event (a move away from that unknown
                // baseline) must count as `pos != last_pos`, i.e. the
                // `None` baseline compares unequal to `Some`.
                let mut pos: Option<(i32, i32)> = None;
                let mut last_pos: Option<(i32, i32)> = None;
                let mut on_input = on_input;
                while !stop2.load(Ordering::Relaxed) {
                    let elapsed = start.elapsed().as_millis() as u64;
                    while events.first().is_some_and(|(t, _)| *t <= elapsed) {
                        let (_, ev) = events.remove(0);
                        match ev {
                            PollEvent::KeyDown(vk) => {
                                keys.insert(vk, true);
                            }
                            PollEvent::KeyUp(vk) => {
                                keys.insert(vk, false);
                            }
                            PollEvent::Cursor(x, y) => pos = Some((x, y)),
                            // No VK state, no cursor move — invisible to
                            // the poll (the LL-hook reference sees it).
                            PollEvent::Wheel => {}
                        }
                    }
                    let mut hit = keys.values().any(|down| *down);
                    if pos != last_pos {
                        hit = true;
                    }
                    last_pos = pos;
                    if hit {
                        let _ =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_input()));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            })
            .expect("spawn sampling watch");
        Box::new(SamplingWatch {
            stop,
            join: Some(handle),
        })
    }

    struct MockPlayback {
        stopped: Cell<bool>,
        /// Thread-flippable stop/pause flags for the pause-freeze
        /// tests (the command runs on the test thread, so a helper
        /// thread flips these mid-wait).
        stopped_flag: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        prompt_value: i32,
        messages: Mutex<Vec<String>>,
        pause_wait_calls: Cell<usize>,
        resume_wait_calls: Cell<usize>,
        stop_calls: Cell<usize>,
        /// Flip the stop flag inside the wait claim — an abort
        /// landing after the bracket is claimed but before the
        /// watch/chords arm.
        stop_on_claim: Cell<bool>,
        /// Flip the stop flag inside `prompt_int` — an abort
        /// landing while the REPEAT count prompt is open, before
        /// the user dismisses it with an answer.
        stop_on_prompt: Cell<bool>,
    }

    impl MockPlayback {
        fn new() -> Self {
            Self {
                stopped: Cell::new(false),
                stopped_flag: Arc::new(AtomicBool::new(false)),
                paused: Arc::new(AtomicBool::new(false)),
                prompt_value: 0,
                messages: Mutex::new(Vec::new()),
                pause_wait_calls: Cell::new(0),
                resume_wait_calls: Cell::new(0),
                stop_calls: Cell::new(0),
                stop_on_claim: Cell::new(false),
                stop_on_prompt: Cell::new(false),
            }
        }
    }

    impl PlaybackHost for MockPlayback {
        fn is_stopped(&self) -> bool {
            self.stopped.get() || self.stopped_flag.load(Ordering::SeqCst)
        }
        fn is_paused(&self) -> bool {
            self.paused.load(Ordering::SeqCst)
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {
            self.stop_calls.set(self.stop_calls.get() + 1);
        }
        fn pause_play_wait_for_user(&mut self) {
            self.pause_wait_calls.set(self.pause_wait_calls.get() + 1);
        }
        fn try_pause_play_wait_for_user(&mut self) -> bool {
            // Model the engine proxy's claim: it fails while a
            // pause is already landed, so the command must freeze
            // (or, once stopped, claim unconditionally) instead of
            // arming underneath the pause. The trait default
            // always succeeds, which hid that path from these
            // tests.
            if self.paused.load(Ordering::SeqCst) {
                return false;
            }
            self.pause_wait_calls.set(self.pause_wait_calls.get() + 1);
            if self.stop_on_claim.get() {
                self.stopped_flag.store(true, Ordering::SeqCst);
            }
            true
        }
        fn resume_play_wait_for_user(&mut self) {
            self.resume_wait_calls.set(self.resume_wait_calls.get() + 1);
        }
        fn prompt_int(&self, _text: &str, default_value: i32) -> i32 {
            if self.stop_on_prompt.get() {
                self.stopped_flag.store(true, Ordering::SeqCst);
            }
            self.prompt_value.max(default_value)
        }
        fn show_message(&self, text: &str) {
            self.messages.lock().unwrap().push(text.to_string());
        }
    }

    struct Fixture {
        host: MockHost,
        playback: MockPlayback,
        repeaters: Vec<RepeatState>,
        settings: Settings,
        commands: Vec<SharedCommand>,
        labels: HashMap<String, usize>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                host: MockHost::new(),
                playback: MockPlayback::new(),
                repeaters: Vec::new(),
                settings: Settings::default(),
                commands: Vec::new(),
                labels: HashMap::new(),
            }
        }

        fn ctx(&mut self) -> CommandContext<'_> {
            let (own_kind, own_mouse_event_code) = probe(&self.commands, 2);
            CommandContext {
                index: 2,
                commands: &self.commands,
                label_commands: &self.labels,
                repeaters: &mut self.repeaters,
                host: &self.host,
                playback: &mut self.playback,
                settings: &self.settings,
                own_kind,
                own_mouse_event_code,
                compiled_runner: false,
                structure: None,
            }
        }
    }

    #[test]
    fn repeat_pushes_state_with_fixed_count() {
        let mut f = Fixture::new();
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 3;
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert_eq!(f.repeaters.len(), 1);
        let s = &f.repeaters[0];
        assert_eq!(s.command_index, 2);
        assert_eq!(s.repeat_count, 3);
        assert_eq!(s.iteration, 0);
    }

    #[test]
    fn repeat_repush_shares_counter_and_count_with_live_entry() {
        // `RepeatersStack.Push(this)` pushes the command OBJECT — a
        // GOTO back-edge re-executing REPEAT while an entry is live
        // (reachable when the repeat has no ENDOREPEAT, so GotoCommand's
        // pop guard doesn't fire) shares `mInternalLoopCounter`/
        // `RepeatCount` across BOTH stack entries.
        let mut f = Fixture::new();
        // Live entry for the SAME command (ctx index == 2).
        f.repeaters.push(RepeatState {
            command_index: 2,
            repeat_count: 3,
            iteration: 5,
            nested_prefix: false,
        });
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 7;
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters.len(), 2);
        // The new entry inherits the shared counter (5), and the
        // resolved RepeatCount is written into BOTH entries.
        assert_eq!(f.repeaters[0].iteration, 5);
        assert_eq!(f.repeaters[1].iteration, 5);
        assert_eq!(f.repeaters[0].repeat_count, 7);
        assert_eq!(f.repeaters[1].repeat_count, 7);
    }

    #[test]
    fn repeat_push_marks_properly_nested_stack_only_when_contained() {
        // The nested-prefix flag gates the O(log n)/O(1) repeater
        // fast paths, so it must be set exactly when the new loop
        // is contained in the current top loop.
        use crate::command::StructureIndex;
        use crate::commands::flow::EndRepeatCommand;
        let host = MockHost::new();
        let settings = Settings::default();
        let labels = HashMap::new();
        // REPEAT REPEAT ENDREPEAT ENDREPEAT REPEAT ENDREPEAT:
        // pushes at 0 then 1 are nested; a later push at 4 while
        // both are live crosses the top loop and clears the flag.
        let commands: Vec<SharedCommand> = vec![
            Arc::new(Mutex::new(RepeatCommand::new())),
            Arc::new(Mutex::new(RepeatCommand::new())),
            Arc::new(Mutex::new(EndRepeatCommand)),
            Arc::new(Mutex::new(EndRepeatCommand)),
            Arc::new(Mutex::new(RepeatCommand::new())),
            Arc::new(Mutex::new(EndRepeatCommand)),
        ];
        let structure = StructureIndex::build(&commands);
        let mut repeaters: Vec<RepeatState> = Vec::new();
        let mut playback = MockPlayback::new();
        for index in [0usize, 1, 4] {
            let mut cmd = RepeatCommand::new();
            cmd.repeat_count = 2;
            let mut cx = CommandContext {
                index,
                commands: &commands,
                label_commands: &labels,
                repeaters: &mut repeaters,
                host: &host,
                playback: &mut playback,
                settings: &settings,
                own_kind: CommandKind::Repeat,
                own_mouse_event_code: None,
                compiled_runner: false,
                structure: Some(&structure),
            };
            assert!(cmd.process(&mut cx).is_none());
        }
        let flags: Vec<bool> = repeaters.iter().map(|r| r.nested_prefix).collect();
        assert_eq!(flags, vec![true, true, false]);
    }

    #[test]
    fn repeat_mode_setters_zero_repeat_count() {
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 5;
        cmd.set_prompt_number_repeats(true);
        assert_eq!(cmd.repeat_count, 0);
        assert!(cmd.prompt_number_repeats());
        cmd.repeat_count = 5;
        cmd.set_clipboard_number_repeats(true);
        assert_eq!(cmd.repeat_count, 0);
        cmd.repeat_count = 5;
        cmd.set_random_number_repeats(true);
        assert_eq!(cmd.repeat_count, 0);
        // Setting false does not zero.
        cmd.set_random_number_repeats(false);
        cmd.repeat_count = 5;
        cmd.set_prompt_number_repeats(false);
        assert_eq!(cmd.repeat_count, 5);
    }

    #[test]
    fn repeat_prompt_count_uses_playback_prompt() {
        let mut f = Fixture::new();
        f.playback.prompt_value = 9;
        let mut cmd = RepeatCommand::new();
        cmd.prompt_text = "How many?".to_string();
        cmd.set_prompt_number_repeats(true);
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters[0].repeat_count, 9);
        assert_eq!(cmd.repeat_count, 9);
    }

    #[test]
    fn repeat_prompt_stopped_at_entry_never_prompts() {
        // A stop landing after the worker's boundary check must not
        // pop the blocking count prompt (entry check, like MESSAGE
        // BOX / SET CLIPBOARD). The stack entry is still pushed so
        // the loop structure stays consistent, with the count at its
        // setter-written value instead of the prompt answer.
        let mut f = Fixture::new();
        f.playback.prompt_value = 9;
        f.playback.stopped.set(true);
        let mut cmd = RepeatCommand::new();
        cmd.prompt_text = "How many?".to_string();
        cmd.set_prompt_number_repeats(true);
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert_eq!(cmd.repeat_count, 0);
        assert_eq!(f.repeaters.len(), 1);
        assert_eq!(f.repeaters[0].repeat_count, 0);
    }

    #[test]
    fn repeat_prompt_stop_during_prompt_keeps_previous_count() {
        // The count prompt blocks until dismissed, so a stop can
        // land while it is open (abort chord / strip stop / Ctrl+C
        // on a terminal) and the answer arrives only afterwards.
        // Like the clipboard arm's re-check after its read, the
        // answer must then be discarded: resolving it rewrites the
        // count the document displays and saves for a run that was
        // already aborted, even though the loop body never runs.
        // The stack entry is still pushed so the loop structure
        // stays consistent, and the next unstopped run prompts and
        // resolves as before.
        let mut f = Fixture::new();
        f.playback.prompt_value = 9;
        f.playback.stop_on_prompt.set(true);
        let mut cmd = RepeatCommand::new();
        cmd.set_prompt_number_repeats(true);
        cmd.repeat_count = 4;
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert_eq!(cmd.repeat_count, 4);
        assert_eq!(f.repeaters.len(), 1);
        assert_eq!(f.repeaters[0].repeat_count, 4);

        // Unstopped again, the same prompt answer resolves.
        f.playback.stop_on_prompt.set(false);
        f.playback.stopped_flag.store(false, Ordering::SeqCst);
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert_eq!(cmd.repeat_count, 9);
        assert_eq!(f.repeaters[1].repeat_count, 9);
    }

    #[test]
    fn repeat_clipboard_count_parses_int_and_keeps_on_garbage() {
        let mut f = Fixture::new();
        *f.host.clipboard.lock().unwrap() = Some("7".to_string());
        let mut cmd = RepeatCommand::new();
        cmd.repeat_count = 4;
        cmd.set_clipboard_number_repeats(true);
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters[0].repeat_count, 7);

        // Non-integer clipboard keeps the previous RepeatCount (C# skips
        // assign). Set the count AFTER enabling the mode — the setter zeroes
        // it, like the specified property setter.
        let mut f2 = Fixture::new();
        *f2.host.clipboard.lock().unwrap() = Some("abc".to_string());
        let mut cmd2 = RepeatCommand::new();
        cmd2.set_clipboard_number_repeats(true);
        cmd2.repeat_count = 4;
        cmd2.process(&mut f2.ctx());
        assert_eq!(f2.repeaters[0].repeat_count, 4);
    }

    #[test]
    fn repeat_clipboard_negative_count_resolves_verbatim() {
        // A negative clipboard count is a valid integer, so it
        // resolves as-is (no warning, no clamping): the loop body
        // then runs once and finishes, like a fixed negative count.
        // A decimal count is not an integer and keeps the previous
        // count instead.
        let mut f = Fixture::new();
        *f.host.clipboard.lock().unwrap() = Some(" -5 ".to_string());
        let mut cmd = RepeatCommand::new();
        cmd.set_clipboard_number_repeats(true);
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters[0].repeat_count, -5);
        assert!(f.host.backend_warnings.lock().unwrap().is_empty());

        let mut f2 = Fixture::new();
        *f2.host.clipboard.lock().unwrap() = Some("2.5".to_string());
        let mut cmd2 = RepeatCommand::new();
        cmd2.set_clipboard_number_repeats(true);
        cmd2.repeat_count = 4;
        cmd2.process(&mut f2.ctx());
        assert_eq!(f2.repeaters[0].repeat_count, 4);
    }

    #[test]
    fn repeat_clipboard_count_garbage_surfaces_warning() {
        // The keep-previous-count fallback above is deliberate, but
        // silent: a macro whose clipboard count source broke loops
        // 0 (or a stale) times with no clue. Surface it once via
        // the warning queue, naming the count actually used and
        // without carrying the clipboard contents.
        let mut f = Fixture::new();
        *f.host.clipboard.lock().unwrap() = Some("not-a-count".to_string());
        let mut cmd = RepeatCommand::new();
        cmd.set_clipboard_number_repeats(true);
        cmd.repeat_count = 4;
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters[0].repeat_count, 4);
        let warnings = f.host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "repeat-clipboard-count-not-integer");
        assert!(warnings[0].1.contains("REPEAT"), "warnings: {warnings:?}");
        assert!(warnings[0].1.contains('4'), "warnings: {warnings:?}");
        assert!(
            !warnings[0].1.contains("not-a-count"),
            "warning must not carry clipboard contents: {warnings:?}"
        );
        drop(warnings);

        // A parseable count stays quiet.
        let mut f2 = Fixture::new();
        *f2.host.clipboard.lock().unwrap() = Some("7".to_string());
        let mut cmd2 = RepeatCommand::new();
        cmd2.set_clipboard_number_repeats(true);
        cmd2.process(&mut f2.ctx());
        assert_eq!(f2.repeaters[0].repeat_count, 7);
        assert!(f2.host.backend_warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn repeat_clipboard_count_read_failure_warns_as_read_failure() {
        // A failed read (the fixture's `None` clipboard — locked,
        // unavailable, or undecodable) is not a non-integer
        // clipboard: the contents were never seen. Keep the
        // previous count like the garbage case, but warn about
        // the read failure under its own key instead of claiming
        // the clipboard holds no integer.
        let mut f = Fixture::new();
        let mut cmd = RepeatCommand::new();
        cmd.set_clipboard_number_repeats(true);
        cmd.repeat_count = 4;
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters[0].repeat_count, 4);
        let warnings = f.host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "repeat-clipboard-count-read-failed");
        assert!(
            warnings[0].1.contains("could not be read"),
            "warnings: {warnings:?}"
        );
        assert!(warnings[0].1.contains('4'), "warnings: {warnings:?}");
    }

    #[test]
    fn repeat_clipboard_count_stop_stays_silent_and_keeps_count() {
        // A stop landing while the clipboard read is in flight
        // must not queue the not-an-integer warning (dialoguing
        // the user who just aborted, and burning the one-time
        // dedup slot), and must not resolve the count either —
        // like the prompt arm, which keeps its setter-written
        // value when stopped. The next unstopped run still
        // surfaces the real warning.
        let mut f = Fixture::new();
        *f.host.clipboard.lock().unwrap() = Some("not-a-count".to_string());
        *f.host.stop_on_clipboard_read.lock().unwrap() = Some(Arc::clone(&f.playback.stopped_flag));
        let mut cmd = RepeatCommand::new();
        cmd.set_clipboard_number_repeats(true);
        cmd.repeat_count = 4;
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert_eq!(cmd.repeat_count, 4);
        assert_eq!(f.repeaters[0].repeat_count, 4);
        assert!(
            f.host.backend_warnings.lock().unwrap().is_empty(),
            "warnings: {:?}",
            f.host.backend_warnings.lock().unwrap()
        );

        // Unstopped again, the same garbage warns — the aborted
        // run did not consume the dedup slot.
        *f.host.stop_on_clipboard_read.lock().unwrap() = None;
        f.playback.stopped_flag.store(false, Ordering::SeqCst);
        assert!(cmd.process(&mut f.ctx()).is_none());
        let warnings = f.host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "repeat-clipboard-count-not-integer");
        drop(warnings);

        // A parseable count read across a stop is discarded too:
        // the aborted command must not rewrite the count the
        // document then displays and saves.
        let mut f2 = Fixture::new();
        *f2.host.clipboard.lock().unwrap() = Some("7".to_string());
        *f2.host.stop_on_clipboard_read.lock().unwrap() =
            Some(Arc::clone(&f2.playback.stopped_flag));
        let mut cmd2 = RepeatCommand::new();
        cmd2.set_clipboard_number_repeats(true);
        cmd2.repeat_count = 4;
        assert!(cmd2.process(&mut f2.ctx()).is_none());
        assert_eq!(cmd2.repeat_count, 4);
        assert_eq!(f2.repeaters[0].repeat_count, 4);
        assert!(f2.host.backend_warnings.lock().unwrap().is_empty());

        // Already stopped at entry: the (potentially blocking)
        // read is skipped entirely, like the prompt arm.
        let mut f3 = Fixture::new();
        *f3.host.clipboard.lock().unwrap() = Some("not-a-count".to_string());
        f3.playback.stopped.set(true);
        let mut cmd3 = RepeatCommand::new();
        cmd3.set_clipboard_number_repeats(true);
        cmd3.repeat_count = 4;
        assert!(cmd3.process(&mut f3.ctx()).is_none());
        assert_eq!(f3.host.clipboard_reads.load(Ordering::SeqCst), 0);
        assert_eq!(cmd3.repeat_count, 4);
        assert_eq!(f3.repeaters.len(), 1);
        assert_eq!(f3.repeaters[0].repeat_count, 4);
        assert!(f3.host.backend_warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn repeat_random_count_is_inclusive_range() {
        let mut f = Fixture::new();
        let mut cmd = RepeatCommand::new();
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = 5;
        cmd.process(&mut f.ctx());
        let n = f.repeaters[0].repeat_count;
        assert!((0..=5).contains(&n), "count {n} out of range");
    }

    #[test]
    fn repeat_random_count_stop_stays_silent_and_keeps_count() {
        // Entry stop check like the prompt/clipboard arms: a stop
        // landing after the worker's boundary check must not pop
        // the invalid-upper-limit error dialog the user then has
        // to dismiss before the abort takes effect, nor draw and
        // rewrite the count the document then displays and saves.
        // The stack entry is still pushed so the loop structure
        // stays consistent. The next unstopped run still surfaces
        // the real error.
        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        let mut cmd = RepeatCommand::new();
        cmd.set_random_number_repeats(true);
        cmd.repeat_count = 4;
        cmd.random_repeats_upper_limit = -2;
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert_eq!(cmd.repeat_count, 4);
        assert_eq!(f.repeaters.len(), 1);
        assert_eq!(f.repeaters[0].repeat_count, 4);
        assert!(
            f.playback.messages.lock().unwrap().is_empty(),
            "messages: {:?}",
            f.playback.messages.lock().unwrap()
        );

        // Unstopped again, the same invalid limit surfaces.
        f.playback.stopped.set(false);
        assert!(cmd.process(&mut f.ctx()).is_none());
        let messages = f.playback.messages.lock().unwrap();
        assert_eq!(messages.len(), 1, "messages: {messages:?}");
        assert!(
            messages[0].contains("random upper limit"),
            "messages: {messages:?}"
        );
        drop(messages);

        // A valid draw across a stop is discarded too: upper 0
        // would deterministically resolve to 0.
        let mut f2 = Fixture::new();
        f2.playback.stopped.set(true);
        let mut cmd2 = RepeatCommand::new();
        cmd2.set_random_number_repeats(true);
        cmd2.repeat_count = 4;
        cmd2.random_repeats_upper_limit = 0;
        assert!(cmd2.process(&mut f2.ctx()).is_none());
        assert_eq!(cmd2.repeat_count, 4);
        assert_eq!(f2.repeaters[0].repeat_count, 4);
        assert!(f2.playback.messages.lock().unwrap().is_empty());

        // Unstopped, the same draw resolves as before.
        f2.playback.stopped.set(false);
        assert!(cmd2.process(&mut f2.ctx()).is_none());
        assert_eq!(cmd2.repeat_count, 0);
    }

    #[test]
    fn repeat_to_line_writes_all_fields_raw() {
        let mut cmd = RepeatCommand::new();
        cmd.prompt_text = "a : b".to_string(); // raw — loader re-joins it
        cmd.set_random_number_repeats(true);
        cmd.repeat_count = 4; // set after the mode flag: the setter zeroes it
        cmd.random_repeats_upper_limit = 9;
        assert_eq!(cmd.to_line(), "REPEAT : 4 : 0 : 0 : a : b : 1 : 9");
    }

    #[test]
    fn repeat_count_source_precedence_prompt_then_clipboard_then_random() {
        // A hand-edited file can carry several mode flags at once;
        // playback resolves exactly one source, in prompt >
        // clipboard > random order. The losing sources must not
        // even be consulted: an invalid random upper limit that
        // would error on its own stays silent while clipboard or
        // prompt wins.
        let mut f = Fixture::new();
        *f.host.clipboard.lock().unwrap() = Some("3".to_string());
        let mut cmd = RepeatCommand::new();
        cmd.set_clipboard_number_repeats(true);
        cmd.set_random_number_repeats(true);
        cmd.random_repeats_upper_limit = -2;
        cmd.process(&mut f.ctx());
        assert_eq!(f.repeaters[0].repeat_count, 3);
        assert!(f.playback.messages.lock().unwrap().is_empty());

        let mut f2 = Fixture::new();
        f2.playback.prompt_value = 5;
        *f2.host.clipboard.lock().unwrap() = Some("3".to_string());
        let mut cmd2 = RepeatCommand::new();
        cmd2.set_prompt_number_repeats(true);
        cmd2.set_clipboard_number_repeats(true);
        cmd2.set_random_number_repeats(true);
        cmd2.random_repeats_upper_limit = -2;
        cmd2.process(&mut f2.ctx());
        assert_eq!(f2.repeaters[0].repeat_count, 5);
        assert!(f2.playback.messages.lock().unwrap().is_empty());
    }

    #[test]
    fn repeat_edit_dialog_fields_round_trip_and_mode_ordering() {
        use crate::command::{EditDialogFields, RepeatDialogFields};
        let fields = |cmd: &RepeatCommand| match cmd.edit_dialog_fields() {
            Some(EditDialogFields::Repeat(f)) => f,
            other => panic!("expected Repeat fields, got {other:?}"),
        };

        // Fixed mode: every field round-trips verbatim, including
        // the inactive random upper limit and a negative count
        // the loader accepts.
        let mut cmd = RepeatCommand::new();
        cmd.apply_edit_dialog_fields(&EditDialogFields::Repeat(RepeatDialogFields {
            repeat_count: -3,
            prompt_number_repeats: false,
            clipboard_number_repeats: false,
            prompt_text: "How many?".to_string(),
            random_number_repeats: false,
            random_repeats_upper_limit: 9,
        }));
        let f = fields(&cmd);
        assert_eq!(f.repeat_count, -3);
        assert_eq!(f.prompt_text, "How many?");
        assert_eq!(f.random_repeats_upper_limit, 9);
        assert_eq!(cmd.to_line(), "REPEAT : -3 : 0 : 0 : How many? : 0 : 9");

        // Switching to a dynamic mode zeroes the stored count
        // (the mode setters run after the count write), while the
        // prompt text and upper limit survive for a later switch
        // back.
        cmd.apply_edit_dialog_fields(&EditDialogFields::Repeat(RepeatDialogFields {
            repeat_count: 7,
            prompt_number_repeats: false,
            clipboard_number_repeats: false,
            prompt_text: "How many?".to_string(),
            random_number_repeats: true,
            random_repeats_upper_limit: 9,
        }));
        let f = fields(&cmd);
        assert_eq!(f.repeat_count, 0);
        assert!(f.random_number_repeats);
        assert_eq!(f.random_repeats_upper_limit, 9);
        assert_eq!(cmd.to_line(), "REPEAT : 0 : 0 : 0 : How many? : 1 : 9");

        // Switching back to fixed takes the count from the fields
        // (not the zeroed stored value) and keeps the upper limit.
        cmd.apply_edit_dialog_fields(&EditDialogFields::Repeat(RepeatDialogFields {
            repeat_count: 4,
            prompt_number_repeats: false,
            clipboard_number_repeats: false,
            prompt_text: "How many?".to_string(),
            random_number_repeats: false,
            random_repeats_upper_limit: 9,
        }));
        let f = fields(&cmd);
        assert_eq!(f.repeat_count, 4);
        assert!(!f.random_number_repeats);
        assert_eq!(f.random_repeats_upper_limit, 9);
    }

    #[test]
    fn wait_for_user_any_input_uses_watch_and_resumes() {
        let mut f = Fixture::new();
        let mut cmd = WaitForUserCommand::new(); // wait_for_anything = true
        let start = Instant::now();
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(f.host.watch_any_input_calls.load(Ordering::SeqCst), 1);
        assert!(f.host.registered.lock().unwrap().is_empty());
        assert_eq!(f.playback.pause_wait_calls.get(), 1);
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
        assert_eq!(f.playback.stop_calls.get(), 0);
    }

    #[test]
    fn wait_for_user_hotkey_path_registers_and_unregisters_own() {
        let mut f = Fixture::new();
        f.host.fire_on_register = vec![88]; // own key fires; abort does not
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.process(&mut f.ctx());

        let registered = f.host.registered.lock().unwrap();
        assert_eq!(registered.len(), 2);
        assert_eq!(
            registered[0],
            (88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL)
        );
        assert_eq!(
            registered[1],
            (f.settings.abort_play_key, f.settings.abort_play_key_mod)
        );
        drop(registered);

        // The tail unregisters are DEFERRED — the command can't reach
        // the engine's `hotkey_ops` mutex, so it records the chords and
        // `resume_play_wait_for_user` drains them serialized (the mock
        // playback here never drains, so assert the pending list).
        assert!(f.host.unregistered.lock().unwrap().is_empty());
        let pending = crate::command::take_wait_user_pending_unregisters();
        assert_eq!(pending.len(), 2);
        // C# the specification unregisters the abort chord
        // first, then the resume chord.
        assert_eq!(
            pending[0],
            (f.settings.abort_play_key, f.settings.abort_play_key_mod)
        );
        assert_eq!(
            pending[1],
            (88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL)
        );
        assert_eq!(f.host.watch_any_input_calls.load(Ordering::SeqCst), 0);
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
    }

    #[test]
    fn wait_for_user_register_failure_skips_wait() {
        let mut f = Fixture::new();
        f.host.register_result = false;
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(500));
        // C# still attempts the abort hotkey even when the resume chord
        // fails — two registration attempts total.
        assert_eq!(f.host.registered.lock().unwrap().len(), 2);
        // C# guards each tail unregister with the Hotkey's `Registered`
        // flag — both registrations failed, so nothing is unregistered.
        assert_eq!(f.host.unregistered.lock().unwrap().len(), 0);
        assert_eq!(f.playback.pause_wait_calls.get(), 1);
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
    }

    #[test]
    fn wait_for_user_abort_play_key_zero_never_registers() {
        // `Hotkey.GetCanRegister` -> `Register` throws
        // NotSupportedException on `Empty` (keyCode == 0) -> returns
        // false, so AbortPlayKey == 0 registers nothing. The macOS
        // backend would happily take vk 0 — the guard must skip the
        // call entirely.
        let mut f = Fixture::new();
        f.settings.abort_play_key = 0;
        f.host.fire_on_register = vec![88]; // resume chord fires
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.process(&mut f.ctx());

        let registered = f.host.registered.lock().unwrap();
        assert_eq!(registered.len(), 1);
        assert_eq!(
            registered[0],
            (88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL)
        );
        drop(registered);

        // Tail unregister only touches the resume chord (abort never
        // registered -> `abort_ok` false -> nothing deferred for it).
        assert!(f.host.unregistered.lock().unwrap().is_empty());
        let pending = crate::command::take_wait_user_pending_unregisters();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0],
            (88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL)
        );
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
    }

    #[test]
    fn wait_for_user_abort_hotkey_stops_playback() {
        let mut f = Fixture::new();
        // Fire only the abort hotkey (settings default Ctrl+Q = 0x51).
        f.host.fire_on_register = vec![f.settings.abort_play_key];
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.process(&mut f.ctx());
        assert_eq!(f.playback.stop_calls.get(), 1);
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
    }

    #[test]
    fn wait_for_user_resume_chord_equal_to_abort_stops_instead_of_resuming() {
        // A stored resume chord identical to the abort chord (the
        // edit dialog only rejects creating the conflict; a file
        // can still carry it) used to arm resume first, so the
        // abort registration failed as a duplicate and pressing
        // the chord resumed playback instead of stopping it. The
        // abort chord must get the single registration slot.
        // Modifier bits outside Alt|Control|Shift|Win can ride in
        // from a hand-edited macro/settings value (the parser keeps
        // the raw int); every backend drops them when arming, so
        // chords differing only by such bits are the SAME chord and
        // must conflict exactly like the identical spelling.
        for (resume_vk, abort_vk, resume_mods, abort_mods) in [
            (
                0x51,
                0x51,
                HotkeyModifiers::CONTROL,
                HotkeyModifiers::CONTROL,
            ),
            // Generic vs left-hand Control spellings of one physical
            // key grab the same chord.
            (
                0x11,
                0xA2,
                HotkeyModifiers::CONTROL,
                HotkeyModifiers::CONTROL,
            ),
            (
                0x51,
                0x51,
                HotkeyModifiers(0x100 | HotkeyModifiers::CONTROL.0),
                HotkeyModifiers::CONTROL,
            ),
            (
                0x51,
                0x51,
                HotkeyModifiers::CONTROL,
                // 0x4000 is MOD_NOREPEAT at the Win32 layer, not a
                // distinct chord.
                HotkeyModifiers(0x4000 | HotkeyModifiers::CONTROL.0),
            ),
            (0x51, 0x51, HotkeyModifiers(-14), HotkeyModifiers::CONTROL),
        ] {
            let mut f = Fixture::new();
            f.settings.abort_play_key = abort_vk;
            f.settings.abort_play_key_mod = abort_mods;
            f.host.fire_on_register = vec![abort_vk];
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = false;
            cmd.key = resume_vk;
            cmd.modifiers = resume_mods;
            cmd.process(&mut f.ctx());
            assert_eq!(
                f.host.registered.lock().unwrap().clone(),
                vec![(abort_vk, abort_mods)],
                "resume {resume_vk:#x}/{resume_mods:?} vs abort \
                 {abort_vk:#x}/{abort_mods:?}: abort only"
            );
            assert_eq!(f.playback.stop_calls.get(), 1, "chord must stop");
            assert_eq!(f.playback.resume_wait_calls.get(), 1);
            assert_eq!(
                crate::command::take_wait_user_pending_unregisters(),
                vec![(abort_vk, abort_mods)]
            );
            let warnings = f.host.backend_warnings.lock().unwrap();
            assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
            assert_eq!(warnings[0].0, "wait-for-user-abort-chord-conflict");
        }
    }

    #[test]
    fn wait_for_user_abort_chord_registration_failure_warns_once() {
        // Playback abort/pause chords are unarmed during the wait,
        // so a failed abort registration leaves no abort hotkey
        // until the wait ends. That must surface once instead of
        // leaving a dead chord during an unbounded wait; the wait
        // itself still ends via the resume chord.
        let mut f = Fixture::new();
        f.host.register_fail_vks = vec![f.settings.abort_play_key];
        f.host.fire_on_register = vec![88]; // resume chord ends the wait
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.registered.lock().unwrap().len(), 2);
        assert_eq!(f.playback.stop_calls.get(), 0);
        // Only the resume chord is deferred-unregistered.
        assert_eq!(
            crate::command::take_wait_user_pending_unregisters(),
            vec![(88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL)]
        );
        cmd.process(&mut f.ctx());
        let _ = crate::command::take_wait_user_pending_unregisters();
        let warnings = f.host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "wait-for-user-abort-chord-unavailable");
        assert!(warnings[0].1.contains("WAIT FOR USER"), "{warnings:?}");
    }

    #[test]
    fn wait_for_user_timeout_counts_registration_time() {
        // The deadline must run from command entry, not from after
        // the resume/abort chords register: a first-use event-tap
        // spawn can block registration for seconds, and anchoring
        // the timeout after it made a 400 ms wait last registration
        // time + 400 ms.
        let mut f = Fixture::new();
        f.host.register_delay_ms = 150; // two chords -> ~300 ms setup
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false; // hotkey path; mock never fires it
        cmd.pause_in_milliseconds = 400;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(350),
            "timeout must be waited out, elapsed {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(550),
            "registration time not counted toward timeout, elapsed {elapsed:?}"
        );
        assert_eq!(
            crate::command::take_wait_user_pending_unregisters().len(),
            2
        );
    }

    #[test]
    fn wait_for_user_paused_at_entry_freezes_before_arming() {
        // Pause is disabled DURING the wait, but a pause landing
        // just before the command starts (strip click / pause-on-
        // mouse racing the command boundary) left is_paused set at
        // entry: the timeout then expired behind the "Paused"
        // status and any input was consumed as the resume signal.
        // Freeze before arming the watch/chords, like the other
        // WAIT commands freeze their deadline and condition.
        let mut f = Fixture::new();
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false; // hotkey path; mock never fires it
        cmd.pause_in_milliseconds = 400;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        // ~300 ms frozen + 400 ms of actual waiting; without the
        // freeze this returns at ~400 ms, still paused.
        assert!(
            elapsed >= Duration::from_millis(600),
            "wait ran while paused at entry: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(1500), "elapsed {elapsed:?}");
        assert_eq!(f.playback.pause_wait_calls.get(), 1);
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
        assert_eq!(
            crate::command::take_wait_user_pending_unregisters().len(),
            2
        );
    }

    #[test]
    fn wait_for_user_stop_breaks_entry_pause_freeze() {
        // The entry freeze must not wedge stop: aborting while
        // paused at entry exits promptly. Nothing was claimed or
        // armed yet, so no bracket/arm/tail runs for a wait that
        // never started (the MESSAGE BOX entry-check rule).
        let mut f = Fixture::new();
        *f.host.poll_events.lock().unwrap() = vec![(60_000, PollEvent::KeyDown(0x41))];
        f.playback.paused.store(true, Ordering::SeqCst);
        let stopped = Arc::clone(&f.playback.stopped_flag);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopped.store(true, Ordering::SeqCst);
        });
        let mut cmd = WaitForUserCommand::new(); // any-input, unbounded
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(elapsed < Duration::from_millis(1000), "elapsed {elapsed:?}");
        assert_eq!(f.playback.pause_wait_calls.get(), 0);
        assert_eq!(f.playback.resume_wait_calls.get(), 0);
        assert_eq!(f.host.watch_any_input_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn wait_for_user_paused_and_stopped_at_entry_does_not_spin() {
        // Paused AND stopped at entry (stop does not promise to
        // clear the pause flag first): the freeze loop exits on
        // stop, but the claim keeps failing on the still-set
        // pause, so retrying it spun forever at full CPU and the
        // worker never finished. Once stopped the command must
        // return before claiming/arming anything — no bracket,
        // no chords, no tail for a wait that never ran. Run on a
        // thread with a receive timeout so a regression fails
        // instead of hanging the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut f = Fixture::new();
            f.playback.paused.store(true, Ordering::SeqCst);
            f.playback.stopped.set(true);
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = false; // hotkey path, unbounded
            cmd.process(&mut f.ctx());
            let pending = crate::command::take_wait_user_pending_unregisters().len();
            let _ = tx.send((
                f.playback.pause_wait_calls.get(),
                f.playback.resume_wait_calls.get(),
                pending,
                f.host.registered.lock().unwrap().len(),
            ));
        });
        let (pause_calls, resume_calls, pending, registered) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("WAIT FOR USER spun on paused+stopped at entry");
        assert_eq!(pause_calls, 0, "stopped wait claimed the bracket");
        assert_eq!(resume_calls, 0, "stopped wait ran the resume tail");
        assert_eq!(pending, 0, "stopped wait deferred unregisters");
        assert_eq!(registered, 0, "stopped wait armed chords");
    }

    #[test]
    fn wait_for_user_stop_after_claim_arms_nothing_but_resumes_bracket() {
        // Stop landing after the bracket claim but before arming:
        // the watch/chords must not arm for a wait that will never
        // poll (arming can block on a first-use event-tap spawn and
        // a chord press in that window would act on a stopped run),
        // but the claimed bracket still resumes exactly once so the
        // playback chords/status the claim tore down are restored.
        for wait_for_anything in [true, false] {
            let mut f = Fixture::new();
            f.playback.stop_on_claim.set(true);
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = wait_for_anything;
            cmd.process(&mut f.ctx());
            assert_eq!(f.playback.pause_wait_calls.get(), 1);
            assert_eq!(f.playback.resume_wait_calls.get(), 1);
            assert_eq!(
                f.host.watch_any_input_calls.load(Ordering::SeqCst),
                0,
                "wait_for_anything={wait_for_anything}: watch armed after stop"
            );
            assert!(
                f.host.registered.lock().unwrap().is_empty(),
                "wait_for_anything={wait_for_anything}: chords armed after stop"
            );
            assert_eq!(
                crate::command::take_wait_user_pending_unregisters().len(),
                0
            );
            assert_eq!(f.playback.stop_calls.get(), 0);
        }
    }

    #[test]
    fn wait_warnings_do_not_fire_when_already_stopped() {
        // A stop landing just before a WAIT command starts means
        // the wait never polls/arms: its degradation warnings
        // (unmatchable window regex, unavailable input watch,
        // abort-chord conflict) must not surface after the abort
        // for a wait that never ran — WAIT FOR CURSOR already
        // guards its warning this way. The warning gates stay
        // unclaimed, so a later run that really waits still warns
        // (pinned by the non-stopped warning tests).
        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "([".to_string();
        cmd.treat_as_regex = true;
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);
        assert!(
            f.host.backend_warnings.lock().unwrap().is_empty(),
            "stopped WAIT FOR WINDOW warned"
        );

        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        f.host.watch_unavailable.store(true, Ordering::SeqCst);
        WaitForUserCommand::new().process(&mut f.ctx());
        assert!(
            f.host.backend_warnings.lock().unwrap().is_empty(),
            "stopped WAIT FOR USER (any-input) warned"
        );
        assert_eq!(
            f.host.watch_any_input_calls.load(Ordering::SeqCst),
            0,
            "stopped WAIT FOR USER armed the input watch"
        );
        assert_eq!(f.playback.pause_wait_calls.get(), 0);
        assert_eq!(f.playback.resume_wait_calls.get(), 0);

        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.key = f.settings.abort_play_key;
        cmd.modifiers = f.settings.abort_play_key_mod;
        cmd.process(&mut f.ctx());
        assert!(
            f.host.backend_warnings.lock().unwrap().is_empty(),
            "stopped WAIT FOR USER (abort-chord conflict) warned"
        );
        assert!(
            f.host.registered.lock().unwrap().is_empty(),
            "stopped WAIT FOR USER armed chords"
        );
        assert_eq!(f.playback.pause_wait_calls.get(), 0);
        assert_eq!(f.playback.resume_wait_calls.get(), 0);
        let _ = crate::command::take_wait_user_pending_unregisters();
    }

    #[test]
    fn wait_window_and_cursor_freeze_before_entry_side_effects() {
        // A pause landing just before the command starts leaves
        // playback paused at entry. The poll loops froze, but the
        // entry side effects ahead of them did not: WAIT FOR
        // CURSOR on a host without a wait-cursor query warned and
        // returned (consumed) behind the "Paused" status instead
        // of freezing like the supported path, and WAIT FOR
        // WINDOW's blank-caption error / unmatchable-regex warning
        // fired while paused. All of them must wait for resume;
        // a stop during the freeze keeps them silent, like a stop
        // already set at entry.
        let mut f = Fixture::new();
        f.host.wait_cursor_supported.store(false, Ordering::SeqCst);
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let start = Instant::now();
        WaitForCursorCommand::new().process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(250),
            "unsupported WAIT FOR CURSOR ran during pause: {elapsed:?}"
        );
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 1);

        // Stop during the entry freeze: no warning for a wait
        // that never ran, and no wedge on the still-set pause.
        let mut f = Fixture::new();
        f.host.wait_cursor_supported.store(false, Ordering::SeqCst);
        f.playback.paused.store(true, Ordering::SeqCst);
        let stopped = Arc::clone(&f.playback.stopped_flag);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopped.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        WaitForCursorCommand::new().process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(elapsed < Duration::from_millis(1000), "elapsed {elapsed:?}");
        assert!(
            f.host.backend_warnings.lock().unwrap().is_empty(),
            "stopped-during-freeze WAIT FOR CURSOR warned"
        );

        // Blank caption: the error waits for resume too.
        let mut f = Fixture::new();
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForWindowCommand::new();
        let start = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cmd.process(&mut f.ctx());
        }));
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(result.is_err(), "blank caption must still error");
        assert!(
            elapsed >= Duration::from_millis(250),
            "blank-caption error fired during pause: {elapsed:?}"
        );
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);

        // Blank caption + stop during the freeze: silent return.
        let mut f = Fixture::new();
        f.playback.paused.store(true, Ordering::SeqCst);
        let stopped = Arc::clone(&f.playback.stopped_flag);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopped.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        WaitForWindowCommand::new().process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(elapsed < Duration::from_millis(1000), "elapsed {elapsed:?}");
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);

        // Unmatchable regex (disappear returns on the first poll):
        // the warning waits for resume.
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "([".to_string();
        cmd.exists = false;
        cmd.treat_as_regex = true;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(250),
            "unmatchable-regex warning fired during pause: {elapsed:?}"
        );
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 1);
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wait_for_process_freezes_before_entry_side_effects() {
        // Same pause-at-entry residual as WAIT FOR WINDOW/CURSOR:
        // the poll loop froze, but the entry paths ahead of it did
        // not — a blank name errored behind the "Paused" status,
        // and a negative timeout returned (consumed) without ever
        // freezing. Both must wait for resume; a stop during the
        // freeze keeps them silent, like a stop already set at
        // entry.
        let mut f = Fixture::new();
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForProcessCommand::new();
        let start = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cmd.process(&mut f.ctx());
        }));
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(result.is_err(), "blank name must still error");
        assert!(
            elapsed >= Duration::from_millis(250),
            "blank-name error fired during pause: {elapsed:?}"
        );
        assert!(f.host.last_process_name.lock().unwrap().is_empty());

        // Blank name + stop during the freeze: silent return.
        let mut f = Fixture::new();
        f.playback.paused.store(true, Ordering::SeqCst);
        let stopped = Arc::clone(&f.playback.stopped_flag);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopped.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        WaitForProcessCommand::new().process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(elapsed < Duration::from_millis(1000), "elapsed {elapsed:?}");
        assert!(f.host.last_process_name.lock().unwrap().is_empty());

        // Negative timeout: consumed only after resume, still
        // without polling.
        let mut f = Fixture::new();
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "ghost".to_string();
        cmd.pause_in_milliseconds = -1;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(250),
            "negative-timeout WAIT FOR PROCESS ran during pause: {elapsed:?}"
        );
        assert!(f.host.last_process_name.lock().unwrap().is_empty());
    }

    #[test]
    fn wait_for_window_blank_caption_errors_without_polling() {
        // Hand-edited blank caption (the dialog rejects it): the
        // blank pattern matches an arbitrary titled window, so
        // appear returned at once and disappear waited for every
        // window to close. Fail clearly before polling, in both
        // modes; a stop already set stays silent. A caption of
        // only collation-ignorable chars (soft hyphen, zero-width
        // space — paste artefacts the dialog's trim does not
        // remove) is blank too: it is invisible in the list and
        // no real title contains it, so appear would hang for
        // the full timeout (forever at 0) and disappear would
        // return at once.
        for caption in ["", "   ", "\u{AD}", " \u{200B} "] {
            for exists in [true, false] {
                for regex in [false, true] {
                    let mut f = Fixture::new();
                    f.host.window_exists_result = true;
                    let mut cmd = WaitForWindowCommand::new();
                    cmd.window_caption = caption.to_string();
                    cmd.exists = exists;
                    cmd.treat_as_regex = regex;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cmd.process(&mut f.ctx());
                    }));
                    assert!(result.is_err(), "caption {caption:?} exists={exists}");
                    assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);
                }
            }
        }
        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        WaitForWindowCommand::new().process(&mut f.ctx());
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn wait_for_process_blank_name_errors_without_polling() {
        // Hand-edited blank name (the dialog rejects it), including
        // ".exe" alone, which the matcher strips to the empty
        // pattern that matches every running process: appear
        // returned at once and disappear waited for every process
        // to exit. Fail clearly before polling, in both modes; a
        // stop already set stays silent. The matcher's suffix
        // strip is culture-sensitive and cuts the last four
        // UTF-16 units, so an ignorable inside/after ".exe"
        // (".e\u{AD}xe", ".exe\u{AD}") and "..exe" all strip to
        // a lone "." — match-all as a regex, any dotted process
        // as a wildcard — and an ignorable-only name is invisible
        // and matches nothing; all are blank here too.
        for name in [
            "",
            "   ",
            "\t",
            ".exe",
            ".EXE",
            " .exe",
            "\u{AD}",
            "\u{AD}.exe",
            ".e\u{AD}xe",
            ".exe\u{AD}",
            "..exe",
        ] {
            for exists in [true, false] {
                for regex in [false, true] {
                    let mut f = Fixture::new();
                    f.host.process_exists_result = true;
                    *f.host.last_process_name.lock().unwrap() = "sentinel".to_string();
                    let mut cmd = WaitForProcessCommand::new();
                    cmd.process_name = name.to_string();
                    cmd.exists = exists;
                    cmd.treat_as_regex = regex;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cmd.process(&mut f.ctx());
                    }));
                    assert!(result.is_err(), "name {name:?} exists={exists}");
                    assert_eq!(
                        f.host.last_process_name.lock().unwrap().clone(),
                        "sentinel",
                        "name {name:?} was polled"
                    );
                }
            }
        }
        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        WaitForProcessCommand::new().process(&mut f.ctx());
        assert!(f.host.last_process_name.lock().unwrap().is_empty());
    }

    #[test]
    fn wait_nul_caption_and_process_error_without_polling() {
        // Hand-edited NUL caption/name (the dialogs reject it;
        // a middle field, so it round-trips save/reload): no
        // window title or process name contains a NUL, so
        // appear mode waited out the full timeout — forever at
        // 0 — and disappear mode returned at once. Fail clearly
        // before polling, in both modes; a stop already set
        // stays silent.
        for bad in ["\0orig", "or\0ig", "orig\0"] {
            for exists in [true, false] {
                for regex in [false, true] {
                    let mut f = Fixture::new();
                    f.host.window_exists_result = true;
                    let mut cmd = WaitForWindowCommand::new();
                    cmd.window_caption = bad.to_string();
                    cmd.exists = exists;
                    cmd.treat_as_regex = regex;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cmd.process(&mut f.ctx());
                    }));
                    assert!(result.is_err(), "caption {bad:?} exists={exists}");
                    assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);

                    let mut f = Fixture::new();
                    f.host.process_exists_result = true;
                    *f.host.last_process_name.lock().unwrap() = "sentinel".to_string();
                    let mut cmd = WaitForProcessCommand::new();
                    cmd.process_name = bad.to_string();
                    cmd.exists = exists;
                    cmd.treat_as_regex = regex;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cmd.process(&mut f.ctx());
                    }));
                    assert!(result.is_err(), "process {bad:?} exists={exists}");
                    assert_eq!(
                        f.host.last_process_name.lock().unwrap().clone(),
                        "sentinel",
                        "process {bad:?} was polled"
                    );
                }
            }
        }
        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "or\0ig".to_string();
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "or\0ig".to_string();
        cmd.process(&mut f.ctx());
        assert!(f.host.last_process_name.lock().unwrap().is_empty());
    }

    #[test]
    fn wait_regex_nul_alternation_polls_instead_of_erroring() {
        // A regex that can match without the literal NUL
        // (alternation, grouped, optional or classed
        // spelling, like the escape spelling) matches a real
        // title/process, so playback polls normally instead
        // of failing on the NUL. The same caption without
        // regex mode — and a regex whose NUL is mandatory —
        // still fails clearly.
        let mut f = Fixture::new();
        f.host.window_exists_result = true;
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad|\0x".to_string();
        cmd.exists = true;
        cmd.treat_as_regex = true;
        cmd.process(&mut f.ctx());
        assert!(f.host.window_exists_calls.load(Ordering::SeqCst) > 0);

        let mut f = Fixture::new();
        f.host.process_exists_result = true;
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "notepad|\0x".to_string();
        cmd.exists = true;
        cmd.treat_as_regex = true;
        cmd.process(&mut f.ctx());
        assert_eq!(
            f.host.last_process_name.lock().unwrap().clone(),
            "notepad|\0x"
        );

        let mut f = Fixture::new();
        f.host.window_exists_result = true;
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "(?:Notepad|\0x)".to_string();
        cmd.exists = true;
        cmd.treat_as_regex = true;
        cmd.process(&mut f.ctx());
        assert!(f.host.window_exists_calls.load(Ordering::SeqCst) > 0);

        for (caption, regex) in [("Notepad|\0x", false), ("a\0|b\0", true), ("[\0]foo", true)] {
            let mut f = Fixture::new();
            f.host.window_exists_result = true;
            let mut cmd = WaitForWindowCommand::new();
            cmd.window_caption = caption.to_string();
            cmd.exists = true;
            cmd.treat_as_regex = regex;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cmd.process(&mut f.ctx());
            }));
            assert!(result.is_err(), "caption {caption:?} regex={regex}");
            assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn wait_process_name_blank_check_keeps_real_names() {
        // Controls for the blank guard above: real names, explicit
        // match-any spellings and a dotted name whose strip leaves
        // more than the lone dot all stay saveable/runnable.
        for name in [
            "foo", "foo.exe", "FOO.EXE", "*", ".*", ".foo.exe", "a b.exe",
        ] {
            assert!(!wait_process_name_is_blank(name), "name {name:?}");
        }
    }

    #[test]
    fn wait_window_caption_blank_check_matches_playback_guard() {
        // The edit dialog shares this check with playback, so
        // ignorable-only captions are rejected at edit time
        // instead of erroring (or hanging) at playback, while
        // real captions — ignorables around a real title and
        // explicit match-any spellings included — stay saveable.
        for caption in ["", "   ", "\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}"] {
            assert!(wait_window_caption_is_blank(caption), "caption {caption:?}");
        }
        for caption in ["Notepad", " \u{AD}Notepad\u{200B} ", "*", ".*"] {
            assert!(
                !wait_window_caption_is_blank(caption),
                "caption {caption:?}"
            );
        }
    }

    #[test]
    fn wait_for_window_returns_fast_when_state_matches() {
        let mut f = Fixture::new();
        f.host.window_exists_result = true;
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Notepad".to_string();
        cmd.exists = true;
        cmd.treat_as_regex = true;
        let start = Instant::now();
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 1);
        assert!(f.host.last_window_regex.load(Ordering::SeqCst));
    }

    #[test]
    fn wait_for_window_negative_timeout_exits_immediately() {
        // `PauseInMilliseconds == 0 || elapsed < timeout`: a negative
        // timeout (only reachable programmatically — the parser abs's at
        // load) fails the comparison on the first check, so the loop body
        // never runs.
        let mut f = Fixture::new();
        f.host.window_exists_result = false; // never appears
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.exists = true;
        cmd.pause_in_milliseconds = -1;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        // Short-circuit: the existence check is never even polled.
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn wait_for_window_timeout_is_not_overshot_by_poll_slice() {
        // A 100 ms timeout must end the wait at ~100 ms, not after a
        // full 500 ms poll slice (the slice is capped at the remaining
        // timeout).
        let mut f = Fixture::new();
        f.host.window_exists_result = false; // never appears
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.exists = true;
        cmd.pause_in_milliseconds = 100;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(90),
            "timeout must be waited out, elapsed {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "100 ms timeout overshot by poll slice, elapsed {elapsed:?}"
        );
    }

    #[test]
    fn wait_for_user_timeout_is_not_overshot_by_pause_slice() {
        // Same cap on the WAIT FOR USER 100 ms slices: a 120 ms timeout
        // ends at ~120 ms, not after two full 100 ms slices (~200 ms).
        let mut f = Fixture::new();
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false; // hotkey path; mock never fires it
        cmd.pause_in_milliseconds = 120;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(110),
            "timeout must be waited out, elapsed {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(170),
            "120 ms timeout overshot by pause slice, elapsed {elapsed:?}"
        );
    }

    #[test]
    fn wait_for_window_stopped_playback_exits() {
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        f.playback.stopped.set(true);
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "X".to_string();
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn wait_for_window_unmatchable_regex_is_logged_and_keeps_silent_false_wait() {
        // Invalid / .NET-only regex: every backend poll is
        // silent-false, so disappear returns at once and appear
        // waits out its timeout. The classification helper is what
        // `process` logs once before the loop — without it both
        // outcomes were indistinguishable from a real result (and
        // appear at timeout 0 hung until stop, unexplained).
        assert!(crate::commands_if::warn_unmatchable_window_regex(
            None, "(["
        ));
        assert!(crate::commands_if::warn_unmatchable_window_regex(
            None,
            "(?(a|b)c|d)Notepad"
        ));
        assert!(!crate::commands_if::warn_unmatchable_window_regex(
            None, "Note.*"
        ));

        // Disappear + unmatchable: false == target, immediate return.
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "([".to_string();
        cmd.exists = false;
        cmd.treat_as_regex = true;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 1);
        // Playback queues the warning for the GUI (once per
        // pattern), not stderr alone.
        {
            let warnings = f.host.backend_warnings.lock().unwrap();
            assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
            assert!(
                warnings[0].1.contains("Window title pattern \"([\""),
                "warnings: {warnings:?}"
            );
        }

        // Appear + unmatchable: waits out the timeout, no hang.
        let mut f2 = Fixture::new();
        f2.host.window_exists_result = false;
        let mut cmd2 = WaitForWindowCommand::new();
        cmd2.window_caption = "([".to_string();
        cmd2.exists = true;
        cmd2.treat_as_regex = true;
        cmd2.pause_in_milliseconds = 100;
        let start2 = Instant::now();
        cmd2.process(&mut f2.ctx());
        let elapsed = start2.elapsed();
        assert!(elapsed >= Duration::from_millis(90), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_millis(300), "elapsed {elapsed:?}");
    }

    #[test]
    fn wait_for_process_passes_raw_name_and_regex_flag() {
        let mut f = Fixture::new();
        f.host.process_exists_result = true;
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "Notepad.EXE".to_string();
        cmd.exists = true;
        cmd.process(&mut f.ctx());
        // The command forwards the RAW name — `FindProcessByName` strips
        // the ".exe" inside the shared matcher for every pass.
        assert_eq!(
            f.host.last_process_name.lock().unwrap().clone(),
            "Notepad.EXE"
        );
        assert!(!f.host.last_process_regex.load(Ordering::SeqCst));

        // Regex lookups pass the raw name through unchanged too.
        let mut f2 = Fixture::new();
        f2.host.process_exists_result = true;
        let mut cmd2 = WaitForProcessCommand::new();
        cmd2.process_name = "note.*.exe".to_string();
        cmd2.treat_as_regex = true;
        cmd2.process(&mut f2.ctx());
        assert_eq!(
            f2.host.last_process_name.lock().unwrap().clone(),
            "note.*.exe"
        );
        assert!(f2.host.last_process_regex.load(Ordering::SeqCst));
    }

    #[test]
    fn wait_for_process_regex_warning_suppressed_when_stop_lands_mid_poll() {
        // WAIT FOR PROCESS polls the stoppable form like WAIT FOR
        // WINDOW: a stop landing during a poll's enumeration must
        // suppress the backend's warn-once regex warning instead
        // of queueing a dialog for the aborted wait (and burning
        // its dedup slot). Disappear mode + an unevaluatable
        // pattern returns after one poll (silent-false == target).
        let pat = "(?(a|b)c|d)chrome";
        let make_cmd = || {
            let mut cmd = WaitForProcessCommand::new();
            cmd.process_name = pat.to_string();
            cmd.exists = false;
            cmd.treat_as_regex = true;
            cmd
        };

        // Control: no stop, the warning queues once.
        let mut f = Fixture::new();
        f.host.process_regex_warning.store(true, Ordering::SeqCst);
        make_cmd().process(&mut f.ctx());
        {
            let warnings = f.host.backend_warnings.lock().unwrap();
            assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
            assert_eq!(warnings[0].0, format!("unmatchable-process-regex:{pat}"));
        }

        // Stop lands mid-poll: no warning queues, and the dedup
        // slot is not burned — a later unstopped run still warns.
        let mut f = Fixture::new();
        f.host.process_regex_warning.store(true, Ordering::SeqCst);
        *f.host.stop_on_process_poll.lock().unwrap() = Some(Arc::clone(&f.playback.stopped_flag));
        make_cmd().process(&mut f.ctx());
        assert!(
            f.host.backend_warnings.lock().unwrap().is_empty(),
            "warning queued for an aborted wait"
        );
        *f.host.stop_on_process_poll.lock().unwrap() = None;
        f.playback.stopped_flag.store(false, Ordering::SeqCst);
        make_cmd().process(&mut f.ctx());
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 1);

        // Already stopped at entry: nothing polls, nothing warns.
        let mut f = Fixture::new();
        f.host.process_regex_warning.store(true, Ordering::SeqCst);
        *f.host.last_process_name.lock().unwrap() = "sentinel".to_string();
        f.playback.stopped.set(true);
        make_cmd().process(&mut f.ctx());
        assert_eq!(f.host.last_process_name.lock().unwrap().clone(), "sentinel");
        assert!(f.host.backend_warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn wait_for_cursor_loops_while_cursor_is_wait() {
        let mut f = Fixture::new();
        f.host.wait_cursor_remaining.store(1, Ordering::SeqCst); // one 500ms slice
        let mut cmd = WaitForCursorCommand::new();
        let start = Instant::now();
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert!(start.elapsed() >= Duration::from_millis(400));

        // Not a wait cursor -> returns immediately.
        let mut f2 = Fixture::new();
        let mut cmd2 = WaitForCursorCommand::new();
        let start2 = Instant::now();
        cmd2.process(&mut f2.ctx());
        assert!(start2.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn wait_for_cursor_unsupported_host_warns_and_does_not_poll() {
        // A host with no wait-cursor query (macOS, Wayland-native,
        // headless) reports `is_wait_cursor() == false` forever, so
        // the command used to no-op silently and the macro raced
        // ahead while the target app was still busy — indistinguishable
        // from "cursor already idle". It must warn once and return
        // without polling the meaningless predicate.
        let mut f = Fixture::new();
        f.host.wait_cursor_supported.store(false, Ordering::SeqCst);
        // Even a predicate that would say "wait" must not be polled:
        // on a real unsupported host it can never say so, and the
        // wait must not sit out poll slices on a fake signal.
        f.host.wait_cursor_remaining.store(3, Ordering::SeqCst);
        let mut cmd = WaitForCursorCommand::new();
        let start = Instant::now();
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "unsupported host must return immediately, took {:?}",
            start.elapsed()
        );
        assert_eq!(
            f.host.wait_cursor_remaining.load(Ordering::SeqCst),
            3,
            "unsupported host must not be polled"
        );
        // The warning must reach the GUI queue, not stderr alone
        // (invisible in the GUI app), and only once per host
        // however often the command runs.
        cmd.process(&mut f.ctx());
        let warnings = f.host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "wait-cursor-unsupported");
        assert!(
            warnings[0].1.contains("WAIT FOR CURSOR"),
            "warnings: {warnings:?}"
        );
    }

    #[test]
    fn wait_for_user_unavailable_watch_queues_gui_warning_once() {
        // Any-input mode on a host that cannot watch input (macOS
        // event-tap spawn failure, headless): the wait can only end
        // via timeout/stop, and the reason must reach the GUI
        // warning queue once — stderr alone left GUI users staring
        // at "Waiting for user..." with input never resuming it.
        let mut f = Fixture::new();
        f.host.watch_unavailable.store(true, Ordering::SeqCst);
        let mut cmd = WaitForUserCommand::new(); // wait_for_anything = true
        cmd.pause_in_milliseconds = 10; // end via timeout, not a hang
        assert!(cmd.process(&mut f.ctx()).is_none());
        assert!(cmd.process(&mut f.ctx()).is_none());
        let warnings = f.host.backend_warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert_eq!(warnings[0].0, "wait-for-user-watch");
        assert!(
            warnings[0].1.contains("WAIT FOR USER"),
            "warnings: {warnings:?}"
        );
    }

    #[test]
    fn wait_warnings_rearm_after_success() {
        // Watch unavailable -> available -> unavailable: the
        // second loss warns again; consecutive losses warn once.
        let mut f = Fixture::new();
        f.host.watch_unavailable.store(true, Ordering::SeqCst);
        let mut cmd = WaitForUserCommand::new();
        cmd.pause_in_milliseconds = 10;
        cmd.process(&mut f.ctx());
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 1);
        f.host.watch_unavailable.store(false, Ordering::SeqCst);
        cmd.process(&mut f.ctx());
        f.host.watch_unavailable.store(true, Ordering::SeqCst);
        cmd.process(&mut f.ctx());
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 2);

        // Wait-cursor unsupported -> supported -> unsupported.
        let mut f = Fixture::new();
        f.host.wait_cursor_supported.store(false, Ordering::SeqCst);
        let mut cmd = WaitForCursorCommand::new();
        cmd.process(&mut f.ctx());
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 1);
        f.host.wait_cursor_supported.store(true, Ordering::SeqCst);
        cmd.process(&mut f.ctx());
        f.host.wait_cursor_supported.store(false, Ordering::SeqCst);
        cmd.process(&mut f.ctx());
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 2);

        // Abort chord unavailable -> registered -> unavailable.
        let mut f = Fixture::new();
        f.host.register_fail_vks = vec![f.settings.abort_play_key];
        f.host.fire_on_register = vec![88];
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.process(&mut f.ctx());
        let _ = crate::command::take_wait_user_pending_unregisters();
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 1);
        f.host.register_fail_vks = Vec::new();
        cmd.process(&mut f.ctx());
        let _ = crate::command::take_wait_user_pending_unregisters();
        f.host.register_fail_vks = vec![f.settings.abort_play_key];
        cmd.process(&mut f.ctx());
        let _ = crate::command::take_wait_user_pending_unregisters();
        assert_eq!(f.host.backend_warnings.lock().unwrap().len(), 2);
    }

    // ---- WAIT FOR USER any-input poll blind spot (reproducing tests) ----
    //
    // Reference: `WaitForUserCommand` any-input mode installs real
    // low-level hooks — `SetWindowsHookEx(WH_KEYBOARD_LL)` +
    // `SetWindowsHookEx(WH_MOUSE_LL)` — which
    // see EVERY input message, including `WM_MOUSEWHEEL` and key
    // taps shorter than any poll interval.
    //
    // Port: `backends/windows/input.rs::watch_any_input` polls
    // `GetAsyncKeyState` (VK 1..0xFE) + cursor position every 25 ms.
    // `spawn_sampling_watch` above models that poll faithfully over a
    // synthetic event schedule, so these tests pin the blind spot at
    // the polling-logic level: input the poll cannot observe never
    // reaches `WaitForUserCommand`, which then waits out its full
    // `PauseInMilliseconds` timeout instead of resuming. The LL-hook
    // rewrite is tracked separately; these tests document current
    // behavior, they do not bless it.

    #[test]
    fn wait_for_user_any_input_misses_sub_poll_tap() {
        // Key down+up 7 ms apart, entirely inside the first 25 ms sample
        // gap (samples land at ~0 ms then ~25 ms — the first check runs
        // before any event can be due, the next sees only the released
        // state). The reference's LL hook would resume instantly.
        let mut f = Fixture::new();
        *f.host.poll_events.lock().unwrap() = vec![
            (10, PollEvent::KeyDown(0x41)), // 'A'
            (17, PollEvent::KeyUp(0x41)),
        ];
        let mut cmd = WaitForUserCommand::new();
        cmd.pause_in_milliseconds = 400;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        // The tap never fired `on_input` — the command ran to its
        // timeout (~400 ms + up to one 100 ms pause slice).
        assert!(
            elapsed >= Duration::from_millis(350),
            "missed tap must wait out the timeout, elapsed {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
        assert!(
            !f.host.watch_fired.load(Ordering::SeqCst),
            "sub-25ms tap must not reach on_input"
        );
        // The tail still ran: pause/resume bracketed the wait.
        assert_eq!(f.playback.pause_wait_calls.get(), 1);
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
    }

    #[test]
    fn wait_for_user_any_input_ignores_scroll_wheel() {
        // Wheel has no VK state and doesn't move the cursor — the poll
        // has NO observable for it, so wheel-only input never fires
        // `on_input`. The reference's WH_MOUSE_LL sees WM_MOUSEWHEEL and
        // resumes.
        let mut f = Fixture::new();
        *f.host.poll_events.lock().unwrap() =
            (0..30).map(|i| (5 + i * 10, PollEvent::Wheel)).collect();
        let mut cmd = WaitForUserCommand::new();
        cmd.pause_in_milliseconds = 400;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(350),
            "wheel-only input must wait out the timeout, elapsed {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
        assert!(
            !f.host.watch_fired.load(Ordering::SeqCst),
            "scroll wheel must not reach on_input"
        );
    }

    #[test]
    fn wait_for_user_any_input_sustained_press_resumes() {
        // Positive control: a key held across a 25 ms sample boundary IS
        // observed — the same poll that misses the tap above catches a
        // sustained press (~25-50 ms detection + ≤100 ms command slice).
        let mut f = Fixture::new();
        *f.host.poll_events.lock().unwrap() = vec![
            (10, PollEvent::KeyDown(0x41)),
            (5000, PollEvent::KeyUp(0x41)),
        ];
        let mut cmd = WaitForUserCommand::new();
        cmd.pause_in_milliseconds = 10000;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(2000),
            "sustained press must resume early, elapsed {elapsed:?}"
        );
        assert!(f.host.watch_fired.load(Ordering::SeqCst));
        assert_eq!(f.playback.resume_wait_calls.get(), 1);
    }

    #[test]
    fn wait_for_user_any_input_cursor_move_resumes() {
        // Cursor delta is the poll's other observable: a `Cursor` event
        // differs from the pre-watch baseline (the real poll seeds
        // `last_pos` with `cursor_pos()` before the loop), so even a
        // single move fires on the first sample that sees it — robust
        // to arbitrary sample-phase drift.
        let mut f = Fixture::new();
        *f.host.poll_events.lock().unwrap() = vec![(30, PollEvent::Cursor(300, 300))];
        let mut cmd = WaitForUserCommand::new();
        cmd.pause_in_milliseconds = 10000;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(2000),
            "cursor move must resume early, elapsed {elapsed:?}"
        );
        assert!(f.host.watch_fired.load(Ordering::SeqCst));
    }

    #[test]
    fn item_colors_match_csharp() {
        // C# WaitForCursorCommand has no ItemColor override -> default Red
        // (only DelayCommand is Gray, Mouse green, Keyboard blue).
        assert_eq!(WaitForCursorCommand::new().item_color(), ItemColor::Red);
        assert_eq!(RepeatCommand::new().item_color(), ItemColor::Red);
        assert_eq!(WaitForUserCommand::new().item_color(), ItemColor::Red);
        assert_eq!(WaitForWindowCommand::new().item_color(), ItemColor::Red);
        assert_eq!(WaitForProcessCommand::new().item_color(), ItemColor::Red);
    }

    #[test]
    fn to_line_formats() {
        assert_eq!(WaitForCursorCommand::new().to_line(), "WAIT FOR CURSOR");

        let w = WaitForUserCommand::new();
        assert_eq!(w.to_line(), "WAIT FOR USER : 88 : 3 : 1 : 0");
        assert_eq!(w.command_name(), "WAIT FOR USER");
        assert_eq!(w.describe()[1], "any");

        let mut win = WaitForWindowCommand::new();
        win.window_caption = "a : b".to_string();
        win.exists = false;
        win.pause_in_milliseconds = 250;
        win.treat_as_regex = true;
        assert_eq!(win.to_line(), "WAIT FOR : a :: b : disappear : 250 : 1");

        let mut proc = WaitForProcessCommand::new();
        proc.process_name = "chrome.exe".to_string();
        proc.pause_in_milliseconds = 0;
        assert_eq!(
            proc.to_line(),
            "WAIT FOR PROCESS : chrome.exe : appear : 0 : 0"
        );
    }

    // ---- WAIT/DELAY boundary audit pins (2026-12-16) ----

    #[test]
    fn wait_for_user_unarmable_key_never_registers_resume_chord() {
        // An unarmable key (unbound, negative, past the byte
        // range from a hand-edited file, or LWin/RWin 91/92 — a
        // modifier the capture control renders as "None") can
        // never register, so the wait is skipped entirely instead
        // of arming a dead chord (or the Win key itself) and
        // waiting forever — but the abort chord is still
        // registered (and deferred-unregistered) exactly like the
        // resume-register-failure path.
        for key in [0, -5, 999, 91, 92] {
            let mut f = Fixture::new();
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = false;
            cmd.key = key;
            let start = Instant::now();
            cmd.process(&mut f.ctx());
            assert!(
                start.elapsed() < Duration::from_millis(200),
                "key {key} must skip the wait"
            );
            let registered = f.host.registered.lock().unwrap();
            assert_eq!(registered.len(), 1, "key {key}: abort chord only");
            assert_eq!(
                registered[0],
                (f.settings.abort_play_key, f.settings.abort_play_key_mod)
            );
            drop(registered);
            let pending = crate::command::take_wait_user_pending_unregisters();
            assert_eq!(pending.len(), 1, "key {key}: abort unregister only");
            assert_eq!(f.playback.stop_calls.get(), 0);
            assert_eq!(f.playback.resume_wait_calls.get(), 1);
        }
        // An in-memory abort chord of 91/92 (pushed without the
        // load/store sanitize) arms nothing either.
        for abort in [91, 92] {
            let mut f = Fixture::new();
            f.settings.abort_play_key = abort;
            let mut cmd = WaitForUserCommand::new();
            cmd.wait_for_anything = false;
            cmd.key = 0;
            cmd.process(&mut f.ctx());
            assert!(
                f.host.registered.lock().unwrap().is_empty(),
                "abort {abort} must not register"
            );
            assert_eq!(
                crate::command::take_wait_user_pending_unregisters().len(),
                0,
                "abort {abort}: nothing armed, nothing to unregister"
            );
        }
    }

    #[test]
    fn wait_commands_exit_immediately_when_playback_stopped() {
        // Stop must break every unbounded (timeout == 0) wait, not just
        // WAIT FOR WINDOW: cursor, process, and both WAIT FOR USER
        // modes. None of these may sit out a poll slice first.
        let mut f = Fixture::new();
        f.host.wait_cursor_remaining.store(100, Ordering::SeqCst);
        f.playback.stopped.set(true);
        let start = Instant::now();
        WaitForCursorCommand::new().process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200), "cursor");

        let mut f = Fixture::new();
        f.host.process_exists_result = true; // disappear never satisfied
        f.playback.stopped.set(true);
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "chrome.exe".to_string();
        cmd.exists = false;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200), "process");

        // Any-input mode with no input ever arriving.
        let mut f = Fixture::new();
        *f.host.poll_events.lock().unwrap() = vec![(60_000, PollEvent::KeyDown(0x41))];
        f.playback.stopped.set(true);
        let mut cmd = WaitForUserCommand::new();
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200), "user/any");
        // Stopped before the claim: no bracket, watch or tail.
        assert_eq!(f.playback.pause_wait_calls.get(), 0);
        assert_eq!(f.playback.resume_wait_calls.get(), 0);
        assert_eq!(f.host.watch_any_input_calls.load(Ordering::SeqCst), 0);

        // Hotkey mode, stopped before the claim: no chords arm, so
        // nothing needs unregistering either.
        let mut f = Fixture::new();
        f.playback.stopped.set(true);
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200), "user/hotkey");
        assert_eq!(f.host.registered.lock().unwrap().len(), 0);
        assert_eq!(
            crate::command::take_wait_user_pending_unregisters().len(),
            0
        );
        assert_eq!(f.playback.pause_wait_calls.get(), 0);
        assert_eq!(f.playback.resume_wait_calls.get(), 0);
        assert_eq!(f.playback.stop_calls.get(), 0);
    }

    #[test]
    fn wait_disappear_already_satisfied_returns_without_sleeping() {
        // The mirror of the appear fast path: a disappear wait whose
        // target is already gone must not burn a 500 ms poll slice.
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.exists = false;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 1);

        let mut f = Fixture::new();
        f.host.process_exists_result = false;
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "ghost.exe".to_string();
        cmd.exists = false;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(*f.host.last_process_name.lock().unwrap(), "ghost.exe");
    }

    #[test]
    fn wait_extreme_timeouts_neither_overflow_nor_hang() {
        // Programmatic extremes (the parser/dialog keep timeouts inside
        // i32 / 0..=1_000_000): i64::MIN behaves like any negative
        // timeout (immediate exit, existence never polled), i64::MAX
        // must not overflow the slice arithmetic before the stop check.
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.pause_in_milliseconds = i64::MIN;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 0);

        let mut f = Fixture::new();
        f.host.process_exists_result = false;
        let mut cmd = WaitForProcessCommand::new();
        cmd.process_name = "ghost.exe".to_string();
        cmd.pause_in_milliseconds = -1;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert!(f.host.last_process_name.lock().unwrap().is_empty());

        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        f.playback.stopped.set(true);
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.pause_in_milliseconds = i64::MAX;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));

        let mut f = Fixture::new();
        let mut cmd = WaitForUserCommand::new();
        cmd.wait_for_anything = false;
        cmd.pause_in_milliseconds = i64::MIN;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(
            crate::command::take_wait_user_pending_unregisters().len(),
            2
        );
    }

    #[test]
    fn wait_timeout_freezes_while_playback_paused() {
        // Pause only parks the worker at command boundaries, so a
        // WAIT whose deadline kept running while paused timed out
        // behind the "Paused" status: on resume the macro proceeded
        // as if the window never appeared, even though the user
        // paused precisely to freeze it. The deadline must freeze
        // for the paused span (and the condition must not be polled
        // or consumed meanwhile).
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            paused.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.pause_in_milliseconds = 400;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        // 400 ms of unpaused waiting + ~600 ms paused; without the
        // freeze this returns at ~400 ms, long before resume.
        assert!(
            elapsed >= Duration::from_millis(800),
            "wait timed out during pause: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
    }

    #[test]
    fn wait_for_cursor_freezes_while_playback_paused() {
        // Same freeze for the unbounded cursor wait: the wait
        // condition must not be consumed while paused (previously
        // the wait completed behind the "Paused" status and the
        // macro parked at the NEXT command instead).
        let mut f = Fixture::new();
        f.host.wait_cursor_remaining.store(1, Ordering::SeqCst);
        f.playback.paused.store(true, Ordering::SeqCst);
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            paused.store(false, Ordering::SeqCst);
        });
        let start = Instant::now();
        WaitForCursorCommand::new().process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        // ~300 ms frozen + one 500 ms poll slice after resume;
        // without the freeze this exits at ~500 ms, still paused.
        assert!(
            elapsed >= Duration::from_millis(650),
            "cursor wait ran during pause: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
    }

    #[test]
    fn wait_stop_breaks_pause_freeze_promptly() {
        // The freeze must not wedge stop: aborting while paused
        // inside an unbounded wait exits promptly (stop clears the
        // pause flag engine-side, and the freeze slices check it).
        let mut f = Fixture::new();
        f.host.window_exists_result = false;
        f.playback.paused.store(true, Ordering::SeqCst);
        let stopped = Arc::clone(&f.playback.stopped_flag);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopped.store(true, Ordering::SeqCst);
        });
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.pause_in_milliseconds = 0; // unbounded
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(elapsed < Duration::from_millis(1000), "elapsed {elapsed:?}");
    }

    #[test]
    fn wait_pause_in_final_chunk_does_not_expire_while_paused() {
        // The poll slice is capped at the remaining timeout, so the
        // final <=50 ms chunk ends exactly at the deadline. A pause
        // landing inside that chunk was only noticed after it — by
        // which time the loop-top timeout check (which ran BEFORE
        // the pause freeze) expired the wait behind the "Paused"
        // status, and resume proceeded immediately instead of with
        // the remaining time. The freeze must win over expiry: the
        // wait ends only after resume, with one last poll.
        let mut f = Fixture::new();
        f.host.window_exists_result = false; // never appears
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            // Polls at ~0 and ~500 ms; the 600 ms deadline's final
            // chunk runs ~550-600 ms. Pause inside it, resume well
            // after the deadline.
            std::thread::sleep(Duration::from_millis(560));
            paused.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(700));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.pause_in_milliseconds = 600;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(1100),
            "wait expired while paused: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
        // Entry poll, ~500 ms poll, and the post-resume final poll.
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn wait_pause_landing_during_slow_poll_does_not_expire_while_paused() {
        // A poll can block (window/process enumeration, a regex
        // step budget): a pause landing while it runs was only
        // noticed after it answered, by which time the deadline
        // had passed during the poll — expiry then ended the wait
        // behind the "Paused" status instead of freezing it, the
        // same hole the final-sleep-chunk freeze closed for the
        // sleep path. The freeze must win: after resume the wait
        // polls once more and only then expires.
        let mut f = Fixture::new();
        f.host.window_exists_result = false; // never appears
        f.host.window_poll_delay_ms = 400;
        *f.host.pause_on_window_poll.lock().unwrap() = Some(Arc::clone(&f.playback.paused));
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            // The poll flips pause at ~400 ms, past the 300 ms
            // deadline; resume well after it.
            std::thread::sleep(Duration::from_millis(900));
            paused.store(false, Ordering::SeqCst);
        });
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Ghost".to_string();
        cmd.pause_in_milliseconds = 300;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(800),
            "wait expired while paused: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
        // The slow entry poll and the post-resume final poll.
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn wait_for_cursor_pause_landing_during_query_does_not_complete_while_paused() {
        // Same hole on the cursor path: a pause landing while the
        // query runs must not let the (already idle) answer
        // complete the wait behind the "Paused" status.
        let mut f = Fixture::new();
        f.host.wait_cursor_remaining.store(0, Ordering::SeqCst);
        *f.host.pause_on_cursor_poll.lock().unwrap() = Some(Arc::clone(&f.playback.paused));
        let paused = Arc::clone(&f.playback.paused);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            paused.store(false, Ordering::SeqCst);
        });
        let start = Instant::now();
        WaitForCursorCommand::new().process(&mut f.ctx());
        let elapsed = start.elapsed();
        flipper.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(400),
            "cursor wait completed while paused: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(2500), "elapsed {elapsed:?}");
    }

    #[test]
    fn wait_polls_once_more_at_the_deadline_before_timing_out() {
        // A timeout shorter than the 500 ms poll interval used to
        // poll exactly once (at entry) and then sleep the whole
        // timeout: a window appearing during that sleep was never
        // observed, and the wait always burned the full timeout.
        // Expiry must be preceded by a final poll at the deadline.
        let mut f = Fixture::new();
        // Absent at the entry poll, present from the next poll on.
        f.host.window_exists_after_calls.store(1, Ordering::SeqCst);
        let mut cmd = WaitForWindowCommand::new();
        cmd.window_caption = "Late".to_string();
        cmd.pause_in_milliseconds = 300;
        let start = Instant::now();
        cmd.process(&mut f.ctx());
        let elapsed = start.elapsed();
        assert_eq!(f.host.window_exists_calls.load(Ordering::SeqCst), 2);
        assert!(elapsed >= Duration::from_millis(250), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_millis(900), "elapsed {elapsed:?}");
    }

    #[test]
    fn wait_edit_dialog_fields_round_trip_and_mode_guard() {
        use crate::command::{
            EditDialogFields, WaitForProcessDialogFields, WaitForUserDialogFields,
            WaitForWindowDialogFields,
        };

        // WAIT FOR USER: saving in any-input mode must NOT overwrite the
        // stored resume chord (the dialog only writes Key/Modifiers in
        // hotkey mode); switching to hotkey mode replaces it.
        let mut cmd = WaitForUserCommand::new();
        cmd.apply_edit_dialog_fields(&EditDialogFields::WaitForUser(WaitForUserDialogFields {
            wait_for_anything: true,
            key: 65,
            modifiers: HotkeyModifiers::SHIFT,
            pause_in_milliseconds: 250,
        }));
        assert!(cmd.wait_for_anything);
        assert_eq!(cmd.key, 88);
        assert_eq!(
            cmd.modifiers,
            HotkeyModifiers::ALT | HotkeyModifiers::CONTROL
        );
        assert_eq!(cmd.pause_in_milliseconds, 250);
        cmd.apply_edit_dialog_fields(&EditDialogFields::WaitForUser(WaitForUserDialogFields {
            wait_for_anything: false,
            key: 65,
            modifiers: HotkeyModifiers::SHIFT,
            pause_in_milliseconds: 0,
        }));
        assert!(!cmd.wait_for_anything);
        assert_eq!(cmd.key, 65);
        assert_eq!(cmd.modifiers, HotkeyModifiers::SHIFT);
        assert_eq!(cmd.describe()[1], "Shift+A");

        // Window/process: every field round-trips through the dialog
        // accessors, and a foreign variant is ignored.
        let mut win = WaitForWindowCommand::new();
        win.apply_edit_dialog_fields(&EditDialogFields::WaitForWindow(
            WaitForWindowDialogFields {
                window_caption: "a : b".to_string(),
                exists: false,
                pause_in_milliseconds: 1000,
                treat_as_regex: true,
            },
        ));
        assert_eq!(win.to_line(), "WAIT FOR : a :: b : disappear : 1000 : 1");
        win.apply_edit_dialog_fields(&EditDialogFields::WaitForProcess(
            WaitForProcessDialogFields {
                process_name: "x.exe".to_string(),
                exists: true,
                pause_in_milliseconds: 0,
                treat_as_regex: false,
            },
        ));
        assert_eq!(win.window_caption, "a : b", "foreign variant ignored");

        let mut proc = WaitForProcessCommand::new();
        proc.apply_edit_dialog_fields(&EditDialogFields::WaitForProcess(
            WaitForProcessDialogFields {
                process_name: "a : b.exe".to_string(),
                exists: false,
                pause_in_milliseconds: 500,
                treat_as_regex: true,
            },
        ));
        assert_eq!(
            proc.to_line(),
            "WAIT FOR PROCESS : a :: b.exe : disappear : 500 : 1"
        );
    }

    #[test]
    fn wait_and_delay_parse_serialize_boundaries() {
        // Parse -> serialize pins for the whole WAIT/DELAY family,
        // including the abs'd timeouts, the sequential tail (a bad
        // ms discards the regex flag too, without a parse error),
        // and DELAY's randomize-field rules.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for (line, expected) in [
            ("WAIT FOR CURSOR", "WAIT FOR CURSOR"),
            (
                "WAIT FOR : a :: b : disappear : -5000 : 1",
                "WAIT FOR : a :: b : disappear : 5000 : 1",
            ),
            (
                "WAIT FOR : t : appear : 2147483647 : 1",
                "WAIT FOR : t : appear : 2147483647 : 1",
            ),
            // Past i32 the i64-stored timeout is kept exactly, with
            // its regex flag (see the saturating test below).
            (
                "WAIT FOR : t : appear : 2147483648 : 1",
                "WAIT FOR : t : appear : 2147483648 : 1",
            ),
            (
                "WAIT FOR PROCESS : a :: b.exe : appear : -2147483648 : 1",
                "WAIT FOR PROCESS : a :: b.exe : appear : 2147483648 : 1",
            ),
            // Any-input mode: key/modifier fields are not even parsed,
            // so garbage there keeps the 88 / Alt|Ctrl defaults; the
            // timeout is abs'd.
            (
                "WAIT FOR USER : garbage : fields : 1 : -250",
                "WAIT FOR USER : 88 : 3 : 1 : 250",
            ),
            (
                "WAIT FOR USER : 0 : 0 : 0 : 0",
                "WAIT FOR USER : 0 : 0 : 0 : 0",
            ),
            // The anything flag is the exact string "1".
            (
                "WAIT FOR USER : 88 : 3 : 2 : 100",
                "WAIT FOR USER : 88 : 3 : 0 : 100",
            ),
            ("DELAY : 0", "DELAY : 0"),
            ("DELAY : -50", "DELAY : -50"),
            // Randomize off: the stored randMs is dropped on serialize
            // (pinned loss, matches the reference).
            ("DELAY : 5 : 0 : 999", "DELAY : 5"),
            ("DELAY : 5 : 1 : -100", "DELAY : 5 : 1 : -100"),
            (
                "DELAY : 2147483647 : 1 : 2147483647",
                "DELAY : 2147483647 : 1 : 2147483647",
            ),
        ] {
            assert_eq!(round_trip(line), expected, "`{line}`");
        }
        // DELAY is i32-stored, so its overflow stays a parse error,
        // as does a randomize flag without its randMs field.
        for line in ["DELAY : 2147483648", "DELAY : 5 : 1"] {
            assert!(crate::mcr::parse_commands(line).is_err(), "`{line}`");
        }
    }

    #[test]
    fn wait_timeout_past_i32_stays_finite_and_round_trips() {
        // The WAIT timeout fields are stored as i64 (and the edit
        // dialogs preserve stored values past their field bound), but
        // the parser read them with the strict i32 grammar: a finite
        // timeout past i32::MAX flipped WAIT FOR WINDOW/PROCESS to
        // timeout 0 — wait forever, regex flag discarded too — and
        // aborted the whole load for WAIT FOR USER. Values inside
        // i64 must be kept exactly (abs'd, like every negative
        // timeout), magnitudes past i64 saturate, and the serialized
        // line must reload to itself instead of to an unbounded wait.
        let round_trip = |line: &str| -> String {
            let cmds =
                crate::mcr::parse_commands(line).unwrap_or_else(|e| panic!("parse `{line}`: {e}"));
            assert_eq!(cmds.len(), 1, "`{line}`");
            let line = cmds[0].lock().unwrap().to_line();
            line
        };
        for (line, expected) in [
            (
                "WAIT FOR : t : appear : 3000000000 : 1",
                "WAIT FOR : t : appear : 3000000000 : 1",
            ),
            (
                "WAIT FOR PROCESS : p : disappear : -3000000000 : 1",
                "WAIT FOR PROCESS : p : disappear : 3000000000 : 1",
            ),
            (
                "WAIT FOR USER : 88 : 3 : 0 : 3000000000",
                "WAIT FOR USER : 88 : 3 : 0 : 3000000000",
            ),
            (
                "WAIT FOR USER : 88 : 3 : 1 : -2147483648",
                "WAIT FOR USER : 88 : 3 : 1 : 2147483648",
            ),
        ] {
            assert_eq!(round_trip(line), expected, "`{line}`");
            assert_eq!(round_trip(expected), expected, "reload `{expected}`");
        }
        // Past i64 the magnitude saturates (both signs, through the
        // abs) instead of wrapping, erroring, or landing on the
        // wait-forever 0.
        for line in [
            "WAIT FOR : t : appear : 99999999999999999999 : 1",
            "WAIT FOR : t : appear : -99999999999999999999 : 1",
            "WAIT FOR PROCESS : p : appear : -9223372036854775808 : 0",
        ] {
            let out = round_trip(line);
            assert!(out.contains(&i64::MAX.to_string()), "`{line}` -> `{out}`");
            assert_eq!(round_trip(&out), out, "reload `{out}`");
        }
        let out = round_trip("WAIT FOR USER : 88 : 3 : 0 : -99999999999999999999");
        assert_eq!(out, format!("WAIT FOR USER : 88 : 3 : 0 : {}", i64::MAX));
        // Malformed spellings keep their old outcomes: the
        // window/process tail defaults both fields, WAIT FOR USER
        // (outside the try) is a load error. A fractional timeout
        // must not silently become a different finite value.
        assert_eq!(
            round_trip("WAIT FOR : t : appear : 1.5 : 1"),
            "WAIT FOR : t : appear : 0 : 0"
        );
        assert!(crate::mcr::parse_commands("WAIT FOR USER : 88 : 3 : 0 : 1.5").is_err());
    }
}
