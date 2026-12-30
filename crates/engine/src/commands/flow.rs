//! Flow / structural commands — ports of `LabelCommand`, `CommentCommand`,
//! `BreakpointCommand`, `GotoCommand`, `ExitLoopCommand`, `ElseCommand`,
//! `EndIfCommand`, `EndRepeatCommand`, `PausePlaybackCommand` and
//! `PlayMacroCommand` from the specification, plus the `SkipToENDIF` /
//! `SkipToELSEOrENDIF` depth-counted scans shared with the IF commands.

use crate::command::{raw_last_field, CommandContext, CommandKind, MacroCommand};

/// The matching ENDREPEAT of the REPEAT at `repeat_index`, depth-counted
/// like the EXIT LOOP scan. `None` for an unterminated REPEAT, whose body
/// runs to the end of the list.
pub(crate) fn matching_endrepeat(ctx: &CommandContext, repeat_index: usize) -> Option<usize> {
    if let Some(end) = ctx.structure.and_then(|s| s.repeat_end(repeat_index)) {
        return end;
    }
    let mut depth = 0usize;
    for i in (repeat_index + 1)..ctx.commands.len() {
        match ctx.command_kind(i) {
            Some(CommandKind::Repeat) => depth += 1,
            Some(CommandKind::EndRepeat) => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// Active repeaters whose matching ENDREPEAT sits before
/// `end_exclusive`, computed in ONE stack scan over the command range
/// instead of one depth-counted scan per repeater. The per-repeater
/// version is quadratic in the nesting depth (each scan re-locks every
/// command between the REPEAT and its ENDREPEAT), and it all runs
/// inside a single `process()` call, so the playback stop flag —
/// checked between commands — cannot interrupt it: a macro nesting
/// REPEAT a few ten-thousand deep and then jumping out (GOTO, EXIT
/// LOOP, an IF/ELSE skip crossing the loops) hung for minutes with
/// stop unresponsive. Parenthesis matching makes the one pass exact:
/// an ENDREPEAT closes the innermost still-open REPEAT, which is the
/// same row the depth-counted scan from that REPEAT finds. The scan
/// only covers `[outermost active REPEAT, end_exclusive)`, so a jump
/// inside a loop still only probes up to its target.
fn repeaters_matched_before(
    ctx: &CommandContext,
    end_exclusive: usize,
) -> std::collections::HashSet<usize> {
    if let Some(structure) = ctx.structure {
        // One lookup per active repeater instead of probing every
        // command between the outermost REPEAT and the target.
        return ctx
            .repeaters
            .iter()
            .filter_map(|r| match structure.repeat_end(r.command_index) {
                Some(Some(end)) if end < end_exclusive => Some(r.command_index),
                _ => None,
            })
            .collect();
    }
    let wanted: std::collections::HashSet<usize> =
        ctx.repeaters.iter().map(|r| r.command_index).collect();
    let mut matched = std::collections::HashSet::new();
    let Some(&start) = wanted.iter().min() else {
        return matched;
    };
    let end = end_exclusive.min(ctx.commands.len());
    if start >= end {
        return matched;
    }
    let mut open: Vec<usize> = Vec::new();
    for i in start..end {
        // Active repeaters always point at their REPEAT row; push it
        // as an opener without probing (the row may be the executing
        // command itself, whose kind is served from the cache anyway).
        if wanted.contains(&i) {
            open.push(i);
            continue;
        }
        match ctx.command_kind(i) {
            Some(CommandKind::Repeat) => open.push(i),
            Some(CommandKind::EndRepeat) => {
                if let Some(repeat) = open.pop() {
                    if wanted.contains(&repeat) {
                        matched.insert(repeat);
                    }
                }
            }
            _ => {}
        }
    }
    matched
}

/// Pop every active repeater whose loop the jump to `target` leaves:
/// its matching ENDREPEAT sits at or before the landing index, so
/// execution resumes outside that loop (crossing IF/REPEAT structure —
/// the ELSE/ENDIF after the ENDREPEAT). Leaving the entry behind made
/// `IF ITERATION` observe a dead loop and let a later stray ENDREPEAT
/// iterate it, the same stale-repeater class GOTO out of a loop pops.
/// An unterminated REPEAT runs to the end of the list, so a forward
/// skip stays inside it and its entry is kept.
fn pop_repeaters_crossed_by_skip(ctx: &mut CommandContext, target: usize) {
    if ctx.repeaters.is_empty() {
        return;
    }
    // Properly nested stack: matching ENDREPEATs do not increase
    // toward the top, so crossed entries form a suffix and each is
    // popped once over the whole playback — amortised O(1) per
    // skip instead of rescanning every active repeater (quadratic
    // across the ELSE/ENDIF skips of deeply nested structure).
    if let (Some(structure), Some(top)) = (ctx.structure, ctx.repeaters.last()) {
        if top.nested_prefix {
            while let Some(top) = ctx.repeaters.last() {
                match structure.repeat_end(top.command_index) {
                    Some(Some(end)) if end <= target => {
                        ctx.repeaters.pop();
                    }
                    _ => break,
                }
            }
            return;
        }
    }
    let crossed = repeaters_matched_before(ctx, target.saturating_add(1));
    if !crossed.is_empty() {
        ctx.repeaters
            .retain(|r| !crossed.contains(&r.command_index));
    }
}

/// `ElseCommand.SkipToENDIF`: scan forward counting nested IFs; the ENDIF
/// at depth 0 terminates the skip (its index is the jump target).
pub(crate) fn skip_to_endif(ctx: &mut CommandContext) -> usize {
    if ctx.own_kind == CommandKind::Else {
        if let Some(target) = ctx.structure.and_then(|s| s.skip_target(ctx.index)) {
            pop_repeaters_crossed_by_skip(ctx, target);
            return target;
        }
    }
    let mut depth = 0usize;
    let mut i = ctx.index;
    while i < ctx.commands.len().saturating_sub(1) {
        i += 1;
        match ctx.command_kind(i) {
            Some(CommandKind::If) => depth += 1,
            Some(CommandKind::EndIf) => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    pop_repeaters_crossed_by_skip(ctx, i);
    i
}

/// `IfMacroCommand.SkipToELSEOrENDIF`: like `skip_to_endif` but stops at
/// the first depth-0 ELSE or ENDIF. Nested ELSEs are ignored; only ENDIF
/// decrements the depth.
pub(crate) fn skip_to_else_or_endif(ctx: &mut CommandContext) -> usize {
    if ctx.own_kind == CommandKind::If {
        if let Some(target) = ctx.structure.and_then(|s| s.skip_target(ctx.index)) {
            pop_repeaters_crossed_by_skip(ctx, target);
            return target;
        }
    }
    let mut depth = 0usize;
    let mut i = ctx.index;
    while i < ctx.commands.len().saturating_sub(1) {
        i += 1;
        let kind = ctx.command_kind(i);
        match kind {
            Some(CommandKind::If) => depth += 1,
            Some(CommandKind::EndIf) | Some(CommandKind::Else) => {
                if depth == 0 {
                    break;
                }
                if kind == Some(CommandKind::EndIf) {
                    depth -= 1;
                }
            }
            _ => {}
        }
    }
    pop_repeaters_crossed_by_skip(ctx, i);
    i
}

/// `LabelCommand` — registers itself in the collection's label map via
/// `label_name()`; playback is a plain no-op.
pub struct LabelCommand {
    pub label_name: String,
}

impl MacroCommand for LabelCommand {
    fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
        None
    }
    fn command_name(&self) -> &'static str {
        "LABEL"
    }
    fn describe(&self) -> Vec<String> {
        vec!["LABEL".to_string(), self.label_name.clone()]
    }
    fn to_line(&self) -> String {
        format!("LABEL : {}", self.label_name)
    }
    fn kind(&self) -> CommandKind {
        CommandKind::Label
    }
    fn label_name(&self) -> Option<&str> {
        Some(&self.label_name)
    }
    fn apply_import_suffix(&mut self, suffix: &str) {
        self.label_name.push_str(suffix);
    }

    // ---- EditLabelForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Label(
            crate::command::LabelDialogFields {
                label_name: self.label_name.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Label(f) = fields {
            self.label_name = f.label_name.clone();
        }
    }
}

/// `CommentCommand`.
pub struct CommentCommand {
    pub text: String,
}

impl MacroCommand for CommentCommand {
    fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
        None
    }
    fn command_name(&self) -> &'static str {
        "COMMENT"
    }
    fn describe(&self) -> Vec<String> {
        vec!["COMMENT".to_string(), self.text.clone()]
    }
    fn to_line(&self) -> String {
        format!("COMMENT : {}", self.text)
    }

    // ---- EditCommentForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Comment(
            crate::command::CommentDialogFields {
                text: self.text.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Comment(f) = fields {
            self.text = f.text.clone();
        }
    }
}

/// `BreakpointCommand` — stops playback.
pub struct BreakpointCommand;

impl MacroCommand for BreakpointCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like MESSAGE BOX: a stop landing after
        // the worker's boundary check already stopped the run —
        // dispatching again only re-runs the host stop path.
        if ctx.playback.is_stopped() {
            return None;
        }
        ctx.playback.stop_playback();
        None
    }
    fn command_name(&self) -> &'static str {
        "BREAKPOINT"
    }
    fn to_line(&self) -> String {
        "BREAKPOINT".to_string()
    }
}

/// `GotoCommand` — jumps to the label's command index. Every active
/// REPEAT whose body does not contain the target is popped (and its
/// counter reset) before jumping, innermost first: a jump out of nested
/// loops leaves no stale repeater behind, and a jump from an inner loop
/// into the outer loop's body pops only the inner one. Missing label =
/// no-op, but warned about once per label name: a renamed/deleted
/// LABEL or a typo otherwise fell through silently and the macro ran
/// the wrong rows with no clue why.
pub struct GotoCommand {
    pub label_name: String,
}

impl MacroCommand for GotoCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like BREAKPOINT/PAUSE PLAYBACK: a stop
        // landing after the worker's boundary check must not
        // dispatch this command — the jump would move
        // `last_cmd_played` (and pop/iterate repeaters) for a run
        // that is already over.
        if ctx.playback.is_stopped() {
            return None;
        }
        // The warning key carries the label name so distinct
        // missing labels each warn once (the host gate dedups
        // repeats, e.g. a GOTO inside a REPEAT), and a jump that
        // lands re-arms it — the label exists now, so a later
        // macro missing it again must warn afresh.
        let warning_key = format!("goto-missing-label:{}", self.label_name);
        let Some(command_index) = ctx.label_index(&self.label_name) else {
            ctx.host.queue_backend_warning(
                &warning_key,
                format!(
                    "GOTO label \"{}\" was not found in this macro, \
                     so the jump was skipped and playback continued \
                     with the next command",
                    crate::display_text::bounded_display_line(
                        &self.label_name,
                        crate::display_text::BoundedLineMode::EscapeInvisible,
                    )
                ),
            );
            return None;
        };
        ctx.host.forget_backend_warning_key(&warning_key);
        if !ctx.repeaters.is_empty() {
            // The boundary of an active loop is its MATCHING
            // EndRepeatCommand — not any later loop's ENDREPEAT, which
            // would make a target between two loops look "inside" the
            // first one. A REPEAT with no matching ENDREPEAT runs to
            // the end of the list, so a forward target is still inside
            // it (a GOTO back-edge re-entering it shares its counter,
            // see `RepeatCommand::process`) — but a target BEFORE the
            // REPEAT has left the loop just like the terminated case:
            // keeping the entry would push another one on every
            // LABEL/GOTO cycle through the REPEAT, growing the stack
            // without bound and leaving stale entries for a later
            // ENDREPEAT to iterate.
            //
            // A loop is left exactly when the target sits before its
            // REPEAT or its matching ENDREPEAT sits strictly before
            // the target. Both are decided by one stack scan up to
            // the target (`repeaters_matched_before`) instead of a
            // depth-counted scan per popped loop, which was quadratic
            // in the nesting depth inside this single call — stop,
            // checked between commands, could not interrupt it.
            // With the precomputed index each checked entry is one
            // lookup; without it, one stack scan decides them all.
            // Either way only entries from the top down to the first
            // containing loop are examined.
            let matched_before = match ctx.structure {
                Some(_) => std::collections::HashSet::new(),
                None => repeaters_matched_before(ctx, command_index),
            };
            let structure = ctx.structure;
            let leaves = |repeat_index: usize| {
                if command_index < repeat_index {
                    return true;
                }
                match structure {
                    Some(structure) => matches!(
                        structure.repeat_end(repeat_index),
                        Some(Some(end)) if end < command_index
                    ),
                    None => matched_before.contains(&repeat_index),
                }
            };
            // Pop innermost-first until a loop containing the target:
            // popping a loop also removes every sibling entry pushed
            // for the SAME REPEAT (one shared loop; a surviving
            // sibling would be stale for `IF ITERATION` / a stray
            // ENDREPEAT and would shield outer loops from this pop).
            // On a properly nested stack there are no siblings and
            // `leaves` is monotone (indices increase, matching
            // ENDREPEATs do not, toward the top), so the popped
            // entries are exactly a suffix: truncate it instead of
            // retaining over the whole stack, which charged
            // O(depth) to every GOTO that popped even one loop —
            // quadratic over a LABEL/GOTO cycle re-entering the
            // innermost of deeply nested loops.
            if ctx.repeaters.last().is_some_and(|top| top.nested_prefix) {
                let mut keep = ctx.repeaters.len();
                while keep > 0 && leaves(ctx.repeaters[keep - 1].command_index) {
                    keep -= 1;
                }
                ctx.repeaters.truncate(keep);
                return Some(command_index);
            }
            // Siblings need not be contiguous, so collect the popped
            // indices first and retain once at the end.
            let mut popped: std::collections::HashSet<usize> = std::collections::HashSet::new();
            let mut top = ctx.repeaters.len();
            while top > 0 {
                top -= 1;
                let repeat_index = ctx.repeaters[top].command_index;
                if popped.contains(&repeat_index) {
                    continue;
                }
                if !leaves(repeat_index) {
                    break;
                }
                popped.insert(repeat_index);
            }
            if !popped.is_empty() {
                ctx.repeaters.retain(|r| !popped.contains(&r.command_index));
            }
        }
        Some(command_index)
    }
    fn command_name(&self) -> &'static str {
        "GOTO"
    }
    fn describe(&self) -> Vec<String> {
        vec!["GOTO".to_string(), self.label_name.clone()]
    }
    fn to_line(&self) -> String {
        format!("GOTO : {}", raw_last_field(&self.label_name))
    }
    fn apply_import_suffix(&mut self, suffix: &str) {
        self.label_name.push_str(suffix);
    }

    // ---- EditGotoForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::Goto(
            crate::command::GotoDialogFields {
                label_name: self.label_name.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::Goto(f) = fields {
            self.label_name = f.label_name.clone();
        }
    }
}

/// The EXIT LOOP target of the row at `ctx.index`: the first
/// ENDREPEAT after it at depth 0 relative to that row, counting
/// nested REPEAT/ENDREPEAT pairs in between. This is deliberately
/// not the innermost active repeater's matching ENDREPEAT: reached
/// by a jump into an inner body whose REPEAT never executed, the
/// scan still lands on the inner ENDREPEAT, and outside any loop
/// it lands on the first stray ENDREPEAT (or none, when every later
/// ENDREPEAT belongs to a later REPEAT). Kept as the fallback for
/// contexts without a precomputed structure index, whose
/// `exit_loop_end` reproduces this scan in O(1) — the scan itself
/// re-probes the whole loop body after the EXIT LOOP on every
/// execution, which is quadratic when an outer loop re-enters a
/// long-bodied inner loop whose EXIT LOOP sits near its top.
fn exit_loop_target_scan(ctx: &CommandContext) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = ctx.index;
    loop {
        i += 1;
        if i >= ctx.commands.len() {
            return None;
        }
        match ctx.command_kind(i) {
            Some(CommandKind::EndRepeat) => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            Some(CommandKind::Repeat) => depth += 1,
            _ => {}
        }
    }
}

/// `ExitLoopCommand` — jumps to the ENDREPEAT its forward scan
/// finds (see `exit_loop_target_scan`), popping every repeater
/// whose loop that jump leaves. No such ENDREPEAT returns
/// `count - 1` (end of list) without popping.
pub struct ExitLoopCommand;

impl MacroCommand for ExitLoopCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like BREAKPOINT/PAUSE PLAYBACK: a stop
        // landing after the worker's boundary check must not
        // dispatch this command — the jump would move
        // `last_cmd_played` and pop repeaters for a run that is
        // already over, and with no active repeater the modal
        // "Stack empty." error would pop over the aborted run.
        if ctx.playback.is_stopped() {
            return None;
        }
        let end = match ctx.structure.and_then(|s| s.exit_loop_end(ctx.index)) {
            Some(end) => end,
            None => exit_loop_target_scan(ctx),
        };
        match end {
            Some(i) => {
                // No active repeater (EXIT LOOP outside any loop, or
                // reached by jumping into a loop body whose REPEAT
                // never executed): popping the empty stack is an
                // error. Report it and continue at the next command
                // — the outcome the engine's panic catch produced
                // when this panicked — without panicking: a caught
                // panic still prints to stderr, and direct process()
                // callers have no catch. Same pattern as the
                // unevaluatable IF conditions.
                if ctx.repeaters.is_empty() {
                    ctx.playback.show_message(&format!(
                        "Error executing command '{}':\nStack empty.",
                        self.command_name()
                    ));
                    return None;
                }
                // Pop every repeater whose loop this jump leaves
                // (matching ENDREPEAT at or before the landing row).
                // Reached by GOTO into an inner body whose REPEAT
                // never executed, the top entry is an OUTER loop
                // whose ENDREPEAT is past the landing row — popping
                // it would kill that loop while jumping only past
                // the inner ENDREPEAT. An unterminated inner REPEAT
                // shares the outer ENDREPEAT as its match, so both
                // entries pop when the jump lands past it.
                pop_repeaters_crossed_by_skip(ctx, i);
                Some(i)
            }
            None => Some(ctx.commands.len() - 1),
        }
    }
    fn command_name(&self) -> &'static str {
        "EXIT LOOP"
    }
    fn to_line(&self) -> String {
        "EXIT LOOP".to_string()
    }
}

/// `ElseCommand` — skips to the matching ENDIF.
pub struct ElseCommand;

impl MacroCommand for ElseCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like BREAKPOINT/PAUSE PLAYBACK: a stop
        // landing after the worker's boundary check must not
        // dispatch this command — the jump would move
        // `last_cmd_played` (and pop/iterate repeaters) for a run
        // that is already over.
        if ctx.playback.is_stopped() {
            return None;
        }
        Some(skip_to_endif(ctx))
    }
    fn command_name(&self) -> &'static str {
        "ELSE"
    }
    fn to_line(&self) -> String {
        "ELSE".to_string()
    }
    fn kind(&self) -> CommandKind {
        CommandKind::Else
    }
}

/// `EndIfCommand` — file keyword is `ENDIF`, display name `END IF`.
pub struct EndIfCommand;

impl MacroCommand for EndIfCommand {
    fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
        None
    }
    fn command_name(&self) -> &'static str {
        "END IF"
    }
    fn describe(&self) -> Vec<String> {
        vec!["ENDIF".to_string()]
    }
    fn to_line(&self) -> String {
        "ENDIF".to_string()
    }
    fn kind(&self) -> CommandKind {
        CommandKind::EndIf
    }
}

/// `EndRepeatCommand` — iterates the innermost repeater; loops back to the
/// REPEAT command (engine +1 resumes at REPEAT+1) or pops and continues.
pub struct EndRepeatCommand;

impl MacroCommand for EndRepeatCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like BREAKPOINT/PAUSE PLAYBACK: a stop
        // landing after the worker's boundary check must not
        // dispatch this command — the jump would move
        // `last_cmd_played` (and pop/iterate repeaters) for a run
        // that is already over.
        if ctx.playback.is_stopped() {
            return None;
        }
        let pos = ctx.repeaters.len().checked_sub(1)?;
        // Only iterate the innermost repeater when THIS row is its
        // matching ENDREPEAT. An extra ENDREPEAT (or one whose REPEAT
        // row was jumped over, so no entry was pushed for it) closes
        // no active loop: iterating whatever happens to be on top
        // would prematurely advance/pop an OUTER loop and skip the
        // rest of its body. A stray ENDREPEAT is a no-op, like the
        // empty-stack case.
        match matching_endrepeat(ctx, ctx.repeaters[pos].command_index) {
            Some(end) if end == ctx.index => {}
            Some(end) if end < ctx.index => {
                // The innermost loop's ENDREPEAT is already behind
                // us (crossing structure left the entry stale):
                // drop it instead of iterating a dead loop. A
                // properly nested stack has no same-REPEAT sibling
                // below, so popping the top is the whole removal.
                if ctx.repeaters[pos].nested_prefix {
                    ctx.repeaters.pop();
                } else {
                    let stale = ctx.repeaters[pos].command_index;
                    ctx.repeaters.retain(|r| r.command_index != stale);
                }
                return None;
            }
            _ => return None,
        }
        let (jump, command_index, iteration) = {
            let state = &mut ctx.repeaters[pos];
            let again = state.iterate();
            (again, state.command_index, state.iteration)
        };
        // `Iterate()` mutates `mInternalLoopCounter` on the shared
        // RepeatCommand object — every live stack entry for the same
        // REPEAT observes it (a GOTO-re-entered REPEAT has multiple
        // entries for one command). Propagate to same-command siblings.
        // A properly nested stack holds each REPEAT once, so there
        // is no sibling to propagate to — scanning the whole stack
        // per ENDREPEAT is quadratic in the nesting depth.
        if !ctx.repeaters[pos].nested_prefix {
            for r in ctx.repeaters.iter_mut() {
                if r.command_index == command_index {
                    r.iteration = iteration;
                }
            }
        }
        if jump {
            return Some(command_index);
        }
        // `RepeatersStack.Pop()` with NO `ResetInternalCounter` —
        // `Iterate()` already zeroed the (shared) counter.
        ctx.repeaters.pop();
        None
    }
    fn command_name(&self) -> &'static str {
        "END REPEAT"
    }
    fn describe(&self) -> Vec<String> {
        vec!["END REPEAT".to_string()]
    }
    fn to_line(&self) -> String {
        "ENDREPEAT".to_string()
    }
    fn kind(&self) -> CommandKind {
        CommandKind::EndRepeat
    }
}

/// `PausePlaybackCommand`.
pub struct PausePlaybackCommand;

impl MacroCommand for PausePlaybackCommand {
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize> {
        // Entry stop check like MESSAGE BOX: the engine's
        // stale-pause guard only runs after the host callback, and
        // a terminal host satisfies the pause by blocking on its
        // Enter prompt there — a stop that already landed must not
        // wait for that dismissal, nor flip a finished run paused.
        if ctx.playback.is_stopped() {
            return None;
        }
        ctx.playback.pause_playback();
        None
    }
    fn command_name(&self) -> &'static str {
        "PAUSE PLAYBACK"
    }
    fn to_line(&self) -> String {
        "PAUSE PLAYBACK".to_string()
    }
}

/// `PlayMacroCommand` — runtime no-op; the collection inlines the file's
/// commands at load time (see `play_macro_path`).
pub struct PlayMacroCommand {
    pub filename: String,
}

impl MacroCommand for PlayMacroCommand {
    fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
        None
    }
    fn command_name(&self) -> &'static str {
        "PLAY MACRO"
    }
    fn describe(&self) -> Vec<String> {
        vec!["PLAY MACRO".to_string(), self.filename.clone()]
    }
    fn to_line(&self) -> String {
        format!("PLAY MACRO : {}", raw_last_field(&self.filename))
    }
    fn play_macro_path(&self) -> Option<String> {
        Some(self.filename.clone())
    }

    // ---- EditPlayMacroForm dialog accessors (batch 4) ----

    fn edit_dialog_fields(&self) -> Option<crate::command::EditDialogFields> {
        Some(crate::command::EditDialogFields::PlayMacro(
            crate::command::PlayMacroDialogFields {
                filename: self.filename.clone(),
            },
        ))
    }

    fn apply_edit_dialog_fields(&mut self, fields: &crate::command::EditDialogFields) {
        if let crate::command::EditDialogFields::PlayMacro(f) = fields {
            self.filename = f.filename.clone();
        }
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{ItemColor, RepeatState, SharedCommand};
    use crate::host::{PlatformHost, PlaybackHost};
    use crate::settings::Settings;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct Stub {
        kind: CommandKind,
    }

    impl MacroCommand for Stub {
        fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "STUB"
        }
        fn to_line(&self) -> String {
            "STUB".to_string()
        }
        fn kind(&self) -> CommandKind {
            self.kind
        }
    }

    struct MockHost;
    impl PlatformHost for MockHost {}

    struct MockPlayback {
        stopped: AtomicBool,
        paused: AtomicBool,
    }
    impl PlaybackHost for MockPlayback {
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::Relaxed)
        }
        fn pause_playback(&mut self) {
            self.paused.store(true, Ordering::Relaxed);
        }
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
        }
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
    }

    fn cmd(kind: CommandKind) -> SharedCommand {
        Arc::new(Mutex::new(Stub { kind }))
    }

    /// Stub whose `kind()` counts probes — pins how far a flow scan
    /// walks (each probe locks the command in production).
    struct CountingStub {
        kind: CommandKind,
        probes: Arc<AtomicUsize>,
    }

    impl MacroCommand for CountingStub {
        fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
            None
        }
        fn command_name(&self) -> &'static str {
            "STUB"
        }
        fn to_line(&self) -> String {
            "STUB".to_string()
        }
        fn kind(&self) -> CommandKind {
            self.probes.fetch_add(1, Ordering::Relaxed);
            self.kind
        }
    }

    fn counting_cmd(kind: CommandKind, probes: &Arc<AtomicUsize>) -> SharedCommand {
        Arc::new(Mutex::new(CountingStub {
            kind,
            probes: probes.clone(),
        }))
    }

    fn ctx<'a>(
        index: usize,
        commands: &'a [SharedCommand],
        labels: &'a HashMap<String, usize>,
        repeaters: &'a mut Vec<RepeatState>,
        host: &'a dyn PlatformHost,
        playback: &'a mut dyn PlaybackHost,
        settings: &'a Settings,
    ) -> CommandContext<'a> {
        let (own_kind, own_mouse_event_code) = crate::command::probe(commands, index);
        CommandContext {
            index,
            commands,
            label_commands: labels,
            repeaters,
            host,
            playback,
            settings,
            own_kind,
            own_mouse_event_code,
            compiled_runner: false,
            structure: None,
        }
    }

    #[test]
    fn goto_jumps_to_label_index() {
        let commands = vec![cmd(CommandKind::Other), cmd(CommandKind::Label)];
        let labels = HashMap::from([("start".to_string(), 1usize)]);
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "start".into(),
        };
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(1));
    }

    #[test]
    fn goto_missing_label_is_noop() {
        let commands = vec![cmd(CommandKind::Other)];
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "nope".into(),
        };
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), None);
    }

    /// Host capturing backend warnings (and re-arms) so a test can
    /// assert what the user would be told.
    #[derive(Default)]
    struct WarningHost {
        warnings: Mutex<Vec<(String, String)>>,
        forgotten: Mutex<Vec<String>>,
    }
    impl PlatformHost for WarningHost {
        fn queue_backend_warning(&self, key: &str, msg: String) {
            self.warnings
                .lock()
                .unwrap()
                .push((key.to_string(), msg));
        }
        fn forget_backend_warning_key(&self, key: &str) {
            self.forgotten.lock().unwrap().push(key.to_string());
        }
    }

    #[test]
    fn goto_missing_label_warns_instead_of_silent_fallthrough() {
        // A renamed/deleted LABEL (or a typo) left GOTO silently
        // falling through to the next command: the macro ran the
        // wrong rows with no clue why. The jump stays a no-op,
        // but the user is told which label is missing; a later
        // successful jump to that name re-arms the warning.
        let commands = vec![cmd(CommandKind::Other), cmd(CommandKind::Label)];
        let labels = HashMap::from([("start".to_string(), 1usize)]);
        let mut repeaters = Vec::new();
        let host = WarningHost::default();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut missing = GotoCommand {
            label_name: "strat".into(),
        };
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(missing.process(&mut cx), None);
        let warnings = host.warnings.lock().unwrap().clone();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].0.contains("strat"),
            "warning key must name the label so distinct missing \
             labels each warn once: {warnings:?}"
        );
        assert!(
            warnings[0].1.contains("strat"),
            "warning must name the missing label: {warnings:?}"
        );

        // A jump that lands warns about nothing and re-arms the
        // missing-label warning for that name.
        let mut ok = GotoCommand {
            label_name: "start".into(),
        };
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(ok.process(&mut cx), Some(1));
        assert_eq!(host.warnings.lock().unwrap().len(), 1);
        let forgotten = host.forgotten.lock().unwrap().clone();
        assert_eq!(forgotten.len(), 1, "forgotten: {forgotten:?}");
        assert!(forgotten[0].contains("start"), "forgotten: {forgotten:?}");
    }

    #[test]
    fn goto_inside_repeat_pops_repeater_when_target_outside() {
        // REPEAT@0 .. ENDOREPEAT@3 ; label "out"@5 is outside -> pop.
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::Label),
        ];
        let labels = HashMap::from([("out".to_string(), 5usize)]);
        let mut repeaters = vec![RepeatState::new(0, 3)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "out".into(),
        };
        let mut cx = ctx(
            1,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(5));
        assert!(repeaters.is_empty());
    }

    #[test]
    fn goto_inside_repeat_keeps_repeater_when_target_inside() {
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::Label),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
        ];
        let labels = HashMap::from([("in".to_string(), 2usize)]);
        let mut repeaters = vec![RepeatState::new(0, 3)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "in".into(),
        };
        let mut cx = ctx(
            1,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(2));
        assert_eq!(repeaters.len(), 1);
    }

    #[test]
    fn goto_before_unterminated_repeat_pops_repeater() {
        // LABEL@0, REPEAT@1 (no ENDREPEAT anywhere), GOTO@2 -> "top"@0
        // is BEFORE the REPEAT: the jump leaves the loop, so the entry
        // must pop like the terminated case. Keeping it pushed a fresh
        // entry on every LABEL/GOTO cycle through the REPEAT.
        let commands = vec![
            cmd(CommandKind::Label),
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
        ];
        let labels = HashMap::from([("top".to_string(), 0usize)]);
        let mut repeaters = vec![RepeatState::new(1, 3)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "top".into(),
        };
        let mut cx = ctx(
            2,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(0));
        assert!(repeaters.is_empty());
    }

    #[test]
    fn goto_forward_inside_unterminated_repeat_keeps_repeater() {
        // REPEAT@0 (no ENDREPEAT) runs to the end of the list, so a
        // forward target@2 is still inside its body: keep the entry.
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::Label),
        ];
        let labels = HashMap::from([("in".to_string(), 2usize)]);
        let mut repeaters = vec![RepeatState::new(0, 3)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "in".into(),
        };
        let mut cx = ctx(
            1,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(2));
        assert_eq!(repeaters.len(), 1);
    }

    #[test]
    fn goto_before_inner_unterminated_repeat_keeps_outer() {
        // REPEAT A@0, LABEL mid@1, REPEAT B@2, GOTO@3, ENDREPEAT@4 —
        // the sole ENDREPEAT is B's match, so A is unterminated.
        // Jumping to "mid"@1 leaves B (target before B) but stays
        // inside A (target after A, whose body runs to the end):
        // pop only B.
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Label),
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
        ];
        let labels = HashMap::from([("mid".to_string(), 1usize)]);
        let mut repeaters = vec![RepeatState::new(0, 3), RepeatState::new(2, 3)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "mid".into(),
        };
        let mut cx = ctx(
            3,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(1));
        assert_eq!(repeaters.len(), 1);
        assert_eq!(repeaters[0].command_index, 0);
    }

    #[test]
    fn goto_repeat_boundary_scan_stops_at_target() {
        // The boundary scan must not walk past the GOTO target: a
        // target before the REPEAT needs no scan, and a target just
        // inside it must not probe the rest of the body up to the
        // ENDREPEAT (each probe locks a command; a tight GOTO loop
        // over a large body paid that per jump).
        let host = MockHost;
        let settings = Settings::default();

        // LABEL top@0, REPEAT@1, 64 body rows, ENDREPEAT, GOTO@67:
        // jumping back above the loop pops it without probing the body.
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands = vec![cmd(CommandKind::Label), cmd(CommandKind::Repeat)];
        commands.extend((0..64).map(|_| counting_cmd(CommandKind::Other, &probes)));
        commands.push(cmd(CommandKind::EndRepeat));
        commands.push(cmd(CommandKind::Other));
        let labels = HashMap::from([("top".to_string(), 0usize)]);
        let mut repeaters = vec![RepeatState::new(1, 3)];
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let mut c = GotoCommand {
            label_name: "top".into(),
        };
        let mut cx = ctx(
            67,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(0));
        assert!(repeaters.is_empty());
        assert_eq!(probes.load(Ordering::Relaxed), 0);

        // REPEAT@0, LABEL in@1, 64 body rows, ENDREPEAT, GOTO@67:
        // jumping to just inside the loop keeps the repeater, again
        // without probing the body past the target.
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands = vec![cmd(CommandKind::Repeat), cmd(CommandKind::Label)];
        commands.extend((0..64).map(|_| counting_cmd(CommandKind::Other, &probes)));
        commands.push(cmd(CommandKind::EndRepeat));
        commands.push(cmd(CommandKind::Other));
        let labels = HashMap::from([("in".to_string(), 1usize)]);
        let mut repeaters = vec![RepeatState::new(0, 3)];
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let mut c = GotoCommand {
            label_name: "in".into(),
        };
        let mut cx = ctx(
            67,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(1));
        assert_eq!(repeaters.len(), 1);
        assert_eq!(probes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn deeply_nested_repeat_jump_out_probes_linearly() {
        // Regression: popping crossed repeaters used to run one
        // depth-counted scan per active loop, all inside a single
        // process() call — quadratic in the nesting depth with the
        // stop flag (checked between commands) unable to interrupt.
        // The one-pass matching must probe each command O(1) times.
        const DEPTH: usize = 512;
        let host = MockHost;
        let settings = Settings::default();

        // REPEAT xDEPTH, GOTO@DEPTH, ENDREPEAT xDEPTH, LABEL out:
        // jumping past every loop pops all DEPTH repeaters.
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands: Vec<SharedCommand> = (0..DEPTH)
            .map(|_| counting_cmd(CommandKind::Repeat, &probes))
            .collect();
        commands.push(counting_cmd(CommandKind::Other, &probes));
        commands.extend((0..DEPTH).map(|_| counting_cmd(CommandKind::EndRepeat, &probes)));
        commands.push(counting_cmd(CommandKind::Label, &probes));
        let out = commands.len() - 1;
        let labels = HashMap::from([("out".to_string(), out)]);
        let mut repeaters: Vec<RepeatState> = (0..DEPTH).map(|i| RepeatState::new(i, 3)).collect();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let mut c = GotoCommand {
            label_name: "out".into(),
        };
        let mut cx = ctx(
            DEPTH,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(out));
        assert!(repeaters.is_empty());
        assert!(
            probes.load(Ordering::Relaxed) <= 2 * commands.len(),
            "probes {} for {} commands",
            probes.load(Ordering::Relaxed),
            commands.len()
        );

        // REPEAT xDEPTH, EXIT LOOP@DEPTH, ENDREPEAT xDEPTH: exits
        // only the innermost loop, also with linear probing.
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands: Vec<SharedCommand> = (0..DEPTH)
            .map(|_| counting_cmd(CommandKind::Repeat, &probes))
            .collect();
        commands.push(counting_cmd(CommandKind::Other, &probes));
        commands.extend((0..DEPTH).map(|_| counting_cmd(CommandKind::EndRepeat, &probes)));
        let labels = HashMap::new();
        let mut repeaters: Vec<RepeatState> = (0..DEPTH).map(|i| RepeatState::new(i, 3)).collect();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let mut c = ExitLoopCommand;
        let mut cx = ctx(
            DEPTH,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(DEPTH + 1));
        assert_eq!(repeaters.len(), DEPTH - 1);
        assert_eq!(repeaters.last().unwrap().command_index, DEPTH - 2);
        assert!(
            probes.load(Ordering::Relaxed) <= 2 * commands.len(),
            "probes {} for {} commands",
            probes.load(Ordering::Relaxed),
            commands.len()
        );
    }

    #[test]
    fn exit_loop_finds_matching_endrepeat_with_nesting() {
        // 0 EXIT LOOP, 1 REPEAT, 2 REPEAT, 3 ENDOREPEAT, 4 ENDOREPEAT,
        // 5 ENDOREPEAT — the two nested pairs are skipped, match is @5.
        let commands = vec![
            cmd(CommandKind::Other),
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Repeat),
            cmd(CommandKind::EndRepeat),
            cmd(CommandKind::EndRepeat),
            cmd(CommandKind::EndRepeat),
        ];
        let labels = HashMap::new();
        let mut repeaters = vec![RepeatState::new(1, 2)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = ExitLoopCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(5));
        assert!(repeaters.is_empty());
    }

    #[test]
    fn exit_loop_unterminated_returns_last_index() {
        let commands = vec![
            cmd(CommandKind::Other),
            cmd(CommandKind::Other),
            cmd(CommandKind::Other),
        ];
        let labels = HashMap::new();
        let mut repeaters = vec![RepeatState::new(0, 2)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = ExitLoopCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(2));
    }

    #[test]
    fn else_skips_nested_if_to_endif() {
        // 0 ELSE, 1 IF, 2 ELSE, 3 ENDIF(inner), 4 ENDIF(outer)
        let commands = vec![
            cmd(CommandKind::Else),
            cmd(CommandKind::If),
            cmd(CommandKind::Else),
            cmd(CommandKind::EndIf),
            cmd(CommandKind::EndIf),
        ];
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = ElseCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(4));
    }

    #[test]
    fn skip_to_else_or_endif_stops_at_first_depth0_boundary() {
        // 0 IF, 1 ELSE, 2 IF, 3 ENDIF, 4 ENDIF
        let commands = vec![
            cmd(CommandKind::If),
            cmd(CommandKind::Else),
            cmd(CommandKind::If),
            cmd(CommandKind::EndIf),
            cmd(CommandKind::EndIf),
        ];
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(skip_to_else_or_endif(&mut cx), 1);
    }

    #[test]
    fn double_else_skips_to_endif_from_either_else() {
        // Malformed IF with two ELSEs: 0 IF, 1 ELSE, 2 ELSE, 3 ENDIF.
        // A false IF lands on the first ELSE (index 1); running into
        // the second ELSE skips to the ENDIF. A true IF hits the
        // first ELSE, whose skip must pass the second ELSE (not stop
        // on it) and land on the ENDIF.
        let commands = vec![
            cmd(CommandKind::If),
            cmd(CommandKind::Else),
            cmd(CommandKind::Else),
            cmd(CommandKind::EndIf),
        ];
        let labels = HashMap::new();
        let host = MockHost;
        let settings = Settings::default();
        for index in [1usize, 2] {
            let mut repeaters = Vec::new();
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut c = ElseCommand;
            let mut cx = ctx(
                index,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(c.process(&mut cx), Some(3), "ELSE at {index}");
        }
        // And the false-IF scan stops at the FIRST else.
        let mut repeaters = Vec::new();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(skip_to_else_or_endif(&mut cx), 1);
    }

    #[test]
    fn endrepeat_iterates_then_pops() {
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
        ];
        let labels = HashMap::new();
        let mut repeaters = vec![RepeatState::new(0, 2)];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = EndRepeatCommand;
        // First ENDOREPEAT: iteration 1 <= count-1 -> jump back to REPEAT@0.
        let mut cx = ctx(
            2,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(0));
        assert_eq!(repeaters.len(), 1);
        // Second: iteration 2 > count-1 -> reset + pop -> None.
        let mut cx = ctx(
            2,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), None);
        assert!(repeaters.is_empty());
    }

    #[test]
    fn endrepeat_iterate_propagates_to_same_command_siblings() {
        // Two live entries for the SAME REPEAT (a GOTO back-edge
        // re-executed it): the specified `Iterate()` mutates the shared
        // command counter, so BOTH entries must advance.
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
        ];
        let labels = HashMap::new();
        let mut repeaters = vec![
            RepeatState {
                command_index: 0,
                repeat_count: 3,
                iteration: 0,
                nested_prefix: false,
            },
            RepeatState {
                command_index: 0,
                repeat_count: 3,
                iteration: 0,
                nested_prefix: false,
            },
        ];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = EndRepeatCommand;
        let mut cx = ctx(
            2,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(0));
        assert_eq!(repeaters[0].iteration, 1);
        assert_eq!(repeaters[1].iteration, 1);
    }

    #[test]
    fn goto_out_pops_same_command_siblings() {
        // REPEAT@0 .. ENDOREPEAT@3 ; label "out"@5 outside -> pop. A
        // second live entry for the same REPEAT is the same shared
        // loop the jump leaves, so it pops too instead of staying
        // stale (and shielding outer loops from the pop loop).
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::Label),
        ];
        let labels = HashMap::from([("out".to_string(), 5usize)]);
        let mut repeaters = vec![
            RepeatState {
                command_index: 0,
                repeat_count: 3,
                iteration: 4,
                nested_prefix: false,
            },
            RepeatState {
                command_index: 0,
                repeat_count: 3,
                iteration: 4,
                nested_prefix: false,
            },
        ];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = GotoCommand {
            label_name: "out".into(),
        };
        let mut cx = ctx(
            1,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(5));
        assert!(repeaters.is_empty());
    }

    #[test]
    fn exit_loop_pops_same_command_siblings() {
        // EXIT LOOP@0 scans: REPEAT@1 -> depth 1, ENDOREPEAT@3 ->
        // depth 0, ENDOREPEAT@4 -> match. The jump lands past the
        // loop's own ENDREPEAT@3, so both sibling entries for the
        // exited REPEAT pop instead of one staying stale.
        let commands = vec![
            cmd(CommandKind::Other),
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
            cmd(CommandKind::EndRepeat),
        ];
        let labels = HashMap::new();
        let mut repeaters = vec![
            RepeatState {
                command_index: 1,
                repeat_count: 3,
                iteration: 4,
                nested_prefix: false,
            },
            RepeatState {
                command_index: 1,
                repeat_count: 3,
                iteration: 4,
                nested_prefix: false,
            },
        ];
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = ExitLoopCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), Some(4));
        assert!(repeaters.is_empty());
    }

    #[test]
    fn endrepeat_without_repeater_is_noop() {
        let commands = vec![cmd(CommandKind::EndRepeat)];
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut c = EndRepeatCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(c.process(&mut cx), None);
    }

    #[test]
    fn breakpoint_stops_and_pause_pauses_playback() {
        let commands = Vec::new();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let settings = Settings::default();
        let mut b = BreakpointCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(b.process(&mut cx), None);
        assert!(playback.stopped.load(Ordering::Relaxed));

        // Fresh run for the pause half: PAUSE PLAYBACK dispatched
        // after a stop must not pause (pinned separately below).
        playback.stopped.store(false, Ordering::Relaxed);
        let mut p = PausePlaybackCommand;
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(p.process(&mut cx), None);
        assert!(playback.paused.load(Ordering::Relaxed));
    }

    #[test]
    fn breakpoint_and_pause_do_not_dispatch_after_stop() {
        // A stop landing after the worker's boundary check must not
        // re-dispatch either command: BREAKPOINT would call
        // stop_playback again on an already-stopped run, and PAUSE
        // PLAYBACK reaches the host before the engine's stale-pause
        // guard — a terminal host blocks on its Enter prompt there,
        // so the abort would wait for a dismissal it never asked
        // for (the MESSAGE BOX entry-check rule).
        struct CountingPlayback {
            stop_calls: usize,
            pause_calls: usize,
        }
        impl PlaybackHost for CountingPlayback {
            fn is_stopped(&self) -> bool {
                true
            }
            fn pause_playback(&mut self) {
                self.pause_calls += 1;
            }
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {
                self.stop_calls += 1;
            }
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
        }
        let commands = Vec::new();
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = CountingPlayback {
            stop_calls: 0,
            pause_calls: 0,
        };
        let settings = Settings::default();
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(BreakpointCommand.process(&mut cx), None);
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(PausePlaybackCommand.process(&mut cx), None);
        assert_eq!(playback.stop_calls, 0, "stopped BREAKPOINT re-stopped");
        assert_eq!(playback.pause_calls, 0, "stopped PAUSE PLAYBACK paused");
    }

    #[test]
    fn flow_jumps_do_not_dispatch_after_stop() {
        // Same entry rule as BREAKPOINT/PAUSE PLAYBACK above: a stop
        // landing after the worker's boundary check (e.g. while it
        // waits on the command lock) must not dispatch the flow
        // command at all. GOTO/EXIT LOOP/ELSE would jump and pop
        // repeaters — moving `last_cmd_played`, so the post-abort
        // selection lands on the jump target instead of the row the
        // abort interrupted — ENDREPEAT would iterate the loop, and
        // an EXIT LOOP with no active repeater would pop its modal
        // "Stack empty." error over the already-aborted run.
        struct StoppedPlayback {
            messages: std::cell::RefCell<Vec<String>>,
        }
        impl PlaybackHost for StoppedPlayback {
            fn is_stopped(&self) -> bool {
                true
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
            fn show_message(&self, text: &str) {
                self.messages.borrow_mut().push(text.to_string());
            }
        }
        // 0 REPEAT, 1 <dispatch row>, 2 ENDREPEAT, 3 ELSE, 4 ENDIF,
        // 5 LABEL end.
        let commands = vec![
            cmd(CommandKind::Repeat),
            cmd(CommandKind::Other),
            cmd(CommandKind::EndRepeat),
            cmd(CommandKind::Else),
            cmd(CommandKind::EndIf),
            cmd(CommandKind::Label),
        ];
        let labels = HashMap::from([("end".to_string(), 5usize)]);
        let host = MockHost;
        let settings = Settings::default();
        let fresh_repeaters = || {
            vec![RepeatState {
                command_index: 0,
                repeat_count: 3,
                iteration: 0,
                nested_prefix: false,
            }]
        };

        // (name, dispatch index, command) — each must be a no-op
        // that leaves the repeater stack untouched.
        let dispatches: Vec<(&str, usize, Box<dyn MacroCommand>)> = vec![
            (
                "GOTO",
                1,
                Box::new(GotoCommand {
                    label_name: "end".into(),
                }),
            ),
            ("EXIT LOOP", 1, Box::new(ExitLoopCommand)),
            ("ELSE", 3, Box::new(ElseCommand)),
            ("ENDREPEAT", 2, Box::new(EndRepeatCommand)),
        ];
        for (name, index, mut command) in dispatches {
            let mut repeaters = fresh_repeaters();
            let mut playback = StoppedPlayback {
                messages: Default::default(),
            };
            let mut cx = ctx(
                index,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            assert_eq!(command.process(&mut cx), None, "stopped {name} jumped");
            assert_eq!(repeaters.len(), 1, "stopped {name} popped a repeater");
            assert_eq!(repeaters[0].iteration, 0, "stopped {name} iterated");
            assert!(
                playback.messages.borrow().is_empty(),
                "stopped {name} showed {:?}",
                playback.messages.borrow()
            );
        }

        // EXIT LOOP with no active repeater: no modal error either.
        let mut repeaters = Vec::new();
        let mut playback = StoppedPlayback {
                messages: Default::default(),
            };
        let mut cx = ctx(
            1,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        assert_eq!(ExitLoopCommand.process(&mut cx), None);
        assert!(
            playback.messages.borrow().is_empty(),
            "stopped EXIT LOOP showed {:?}",
            playback.messages
        );
    }

    #[test]
    fn to_line_and_describe_match_csharp() {
        assert_eq!(
            LabelCommand {
                label_name: "start".into()
            }
            .to_line(),
            "LABEL : start"
        );
        assert_eq!(
            CommentCommand { text: "hi".into() }.to_line(),
            "COMMENT : hi"
        );
        assert_eq!(BreakpointCommand.to_line(), "BREAKPOINT");
        assert_eq!(
            GotoCommand {
                label_name: "l".into()
            }
            .to_line(),
            "GOTO : l"
        );
        assert_eq!(ExitLoopCommand.to_line(), "EXIT LOOP");
        assert_eq!(ElseCommand.to_line(), "ELSE");
        assert_eq!(EndIfCommand.to_line(), "ENDIF");
        assert_eq!(EndIfCommand.command_name(), "END IF");
        assert_eq!(EndRepeatCommand.to_line(), "ENDREPEAT");
        assert_eq!(PausePlaybackCommand.to_line(), "PAUSE PLAYBACK");
        assert_eq!(
            PlayMacroCommand {
                filename: "a.mcr".into()
            }
            .to_line(),
            "PLAY MACRO : a.mcr"
        );

        assert_eq!(
            LabelCommand {
                label_name: "s".into()
            }
            .describe(),
            vec!["LABEL", "s"]
        );
        assert_eq!(EndIfCommand.describe(), vec!["ENDIF"]);
        assert_eq!(
            PlayMacroCommand {
                filename: "a.mcr".into()
            }
            .play_macro_path()
            .as_deref(),
            Some("a.mcr")
        );
        assert_eq!(
            LabelCommand {
                label_name: "x".into()
            }
            .kind(),
            CommandKind::Label
        );
        assert_eq!(EndRepeatCommand.kind(), CommandKind::EndRepeat);
        assert_eq!(
            CommentCommand { text: "t".into() }.item_color(),
            ItemColor::Red
        );
    }

    #[test]
    fn label_goto_dialog_fields_round_trip_through_save_reload() {
        // The edit dialogs store the name through these fields, and
        // playback matches LABEL/GOTO names exactly — so a name the
        // dialog accepts must come back byte-identical after a
        // save/reload on BOTH rows, or the pair silently stops
        // matching (GOTO becomes a no-op). LABEL is a prefix payload
        // and GOTO a re-joined raw last field; pin that the two
        // spellings agree for separator / trailing-colon / padded /
        // ignorable-tail names, not just plain ones. The dialogs
        // also accept an interior NUL, NBSP/tab padding, an
        // ignorable-only name and the literal escape spellings
        // (` :: `, `{#crlf#}` — raw fields, never unescaped), so
        // those pair spellings are pinned here too.
        use crate::command::{EditDialogFields, GotoDialogFields, LabelDialogFields};
        fn label_name(cmd: &dyn MacroCommand) -> String {
            match cmd.edit_dialog_fields() {
                Some(EditDialogFields::Label(f)) => f.label_name,
                other => panic!("expected Label fields, got {other:?}"),
            }
        }
        fn goto_name(cmd: &dyn MacroCommand) -> String {
            match cmd.edit_dialog_fields() {
                Some(EditDialogFields::Goto(f)) => f.label_name,
                other => panic!("expected Goto fields, got {other:?}"),
            }
        }
        for name in [
            "step : one",
            "a :",
            ":",
            " pad ",
            "a :\u{200b}",
            "",
            "a\0b",
            "\u{a0}pad\u{a0}",
            "\tpad\t",
            "\u{200b}",
            "a :: b",
            "{#crlf#}",
        ] {
            let mut label = LabelCommand {
                label_name: "old".into(),
            };
            label.apply_edit_dialog_fields(&EditDialogFields::Label(LabelDialogFields {
                label_name: name.into(),
            }));
            assert_eq!(label_name(&label), name);
            let reloaded = crate::mcr::parse_commands(&format!("{}\n", label.to_line()))
                .unwrap_or_else(|e| panic!("reload LABEL {name:?}: {e}"));
            assert_eq!(reloaded.len(), 1, "LABEL {name:?}");
            assert_eq!(
                label_name(&*reloaded[0].lock().unwrap()),
                name,
                "LABEL {name:?} changed on save/reload"
            );

            let mut goto = GotoCommand {
                label_name: "old".into(),
            };
            goto.apply_edit_dialog_fields(&EditDialogFields::Goto(GotoDialogFields {
                label_name: name.into(),
            }));
            assert_eq!(goto_name(&goto), name);
            let reloaded = crate::mcr::parse_commands(&format!("{}\n", goto.to_line()))
                .unwrap_or_else(|e| panic!("reload GOTO {name:?}: {e}"));
            assert_eq!(reloaded.len(), 1, "GOTO {name:?}");
            assert_eq!(
                goto_name(&*reloaded[0].lock().unwrap()),
                name,
                "GOTO {name:?} changed on save/reload"
            );
        }
        // A fields value for the other command is ignored, and the
        // dialog-less flow rows expose no fields at all.
        let mut label = LabelCommand {
            label_name: "keep".into(),
        };
        label.apply_edit_dialog_fields(&EditDialogFields::Goto(GotoDialogFields {
            label_name: "other".into(),
        }));
        assert_eq!(label_name(&label), "keep");
        let mut goto = GotoCommand {
            label_name: "keep".into(),
        };
        goto.apply_edit_dialog_fields(&EditDialogFields::Label(LabelDialogFields {
            label_name: "other".into(),
        }));
        assert_eq!(goto_name(&goto), "keep");
        assert!(BreakpointCommand.edit_dialog_fields().is_none());
        assert!(ExitLoopCommand.edit_dialog_fields().is_none());
    }

    #[test]
    fn comment_payload_is_not_escaped_like_csharp() {
        // `ToString()` concatenates CommentText raw (no " : " escaping).
        let c = CommentCommand {
            text: "a : b".into(),
        };
        assert_eq!(c.to_line(), "COMMENT : a : b");
    }

    #[test]
    fn structure_index_matches_depth_counted_scans_on_malformed_structure() {
        // The precomputed index must reproduce the original scans
        // exactly on arbitrary (including malformed/crossing)
        // structure, or playback semantics would drift.
        use crate::command::StructureIndex;
        let host = MockHost;
        let settings = Settings::default();
        let labels = HashMap::new();
        let kinds_pool = [
            CommandKind::Repeat,
            CommandKind::EndRepeat,
            CommandKind::If,
            CommandKind::Else,
            CommandKind::EndIf,
            CommandKind::Other,
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _case in 0..300 {
            let len = (next() % 24) as usize;
            let kinds: Vec<CommandKind> = (0..len)
                .map(|_| kinds_pool[(next() % kinds_pool.len() as u64) as usize])
                .collect();
            let commands: Vec<SharedCommand> = kinds.iter().map(|&k| cmd(k)).collect();
            let index = StructureIndex::from_kinds(kinds.clone());
            for i in 0..len {
                let mut repeaters = Vec::new();
                let mut playback = MockPlayback {
                    stopped: AtomicBool::new(false),
                    paused: AtomicBool::new(false),
                };
                let mut cx = ctx(
                    i,
                    &commands,
                    &labels,
                    &mut repeaters,
                    &host,
                    &mut playback,
                    &settings,
                );
                // EXIT LOOP has no dedicated kind, so its target is
                // pinned for every row, not just EXIT LOOP rows.
                assert_eq!(
                    index.exit_loop_end(i),
                    Some(exit_loop_target_scan(&cx)),
                    "exit_loop_end at {i} in {kinds:?}"
                );
                match kinds[i] {
                    CommandKind::Repeat => assert_eq!(
                        index.repeat_end(i),
                        Some(matching_endrepeat(&cx, i)),
                        "repeat_end at {i} in {kinds:?}"
                    ),
                    CommandKind::Else => assert_eq!(
                        index.skip_target(i),
                        Some(skip_to_endif(&mut cx)),
                        "else skip at {i} in {kinds:?}"
                    ),
                    CommandKind::If => assert_eq!(
                        index.skip_target(i),
                        Some(skip_to_else_or_endif(&mut cx)),
                        "if skip at {i} in {kinds:?}"
                    ),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn deeply_nested_endrepeat_and_else_probe_linearly_with_index() {
        // Regression: playback through extreme nesting was
        // quadratic across commands — every ENDREPEAT rescanned
        // its body for its matching REPEAT and every ELSE rescanned
        // to its ENDIF. With the precomputed index both are O(1)
        // probes per command.
        use crate::command::StructureIndex;
        const DEPTH: usize = 512;
        let host = MockHost;
        let settings = Settings::default();
        let labels = HashMap::new();

        // REPEAT xDEPTH, ENDREPEAT xDEPTH, count 1 each: executing
        // every ENDREPEAT pops one repeater, probing O(DEPTH) total.
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands: Vec<SharedCommand> = (0..DEPTH)
            .map(|_| counting_cmd(CommandKind::Repeat, &probes))
            .collect();
        commands.extend((0..DEPTH).map(|_| counting_cmd(CommandKind::EndRepeat, &probes)));
        let index = StructureIndex::build(&commands);
        let mut repeaters: Vec<RepeatState> = (0..DEPTH)
            .map(|i| RepeatState {
                nested_prefix: true,
                ..RepeatState::new(i, 1)
            })
            .collect();
        probes.store(0, Ordering::Relaxed);
        for k in 0..DEPTH {
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut cx = ctx(
                DEPTH + k,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            cx.structure = Some(&index);
            assert_eq!(EndRepeatCommand.process(&mut cx), None);
        }
        assert!(repeaters.is_empty());
        assert!(
            probes.load(Ordering::Relaxed) <= 2 * DEPTH,
            "endrepeat probes {} for depth {DEPTH}",
            probes.load(Ordering::Relaxed)
        );

        // (IF ELSE) xDEPTH, ENDIF xDEPTH: the ELSE at depth k
        // scans over every inner IF/ENDIF pair to its own ENDIF —
        // quadratic across commands without the index.
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands: Vec<SharedCommand> = Vec::new();
        for _ in 0..DEPTH {
            commands.push(counting_cmd(CommandKind::If, &probes));
            commands.push(counting_cmd(CommandKind::Else, &probes));
        }
        commands.extend((0..DEPTH).map(|_| counting_cmd(CommandKind::EndIf, &probes)));
        let index = StructureIndex::build(&commands);
        let mut repeaters: Vec<RepeatState> = Vec::new();
        probes.store(0, Ordering::Relaxed);
        for k in 0..DEPTH {
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut cx = ctx(
                2 * k + 1,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            cx.structure = Some(&index);
            assert_eq!(ElseCommand.process(&mut cx), Some(3 * DEPTH - 1 - k));
        }
        assert!(
            probes.load(Ordering::Relaxed) <= 2 * DEPTH,
            "else probes {} for depth {DEPTH}",
            probes.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn exit_loop_with_index_probes_no_body_and_keeps_malformed_semantics() {
        // Regression: EXIT LOOP forward-scanned to its ENDREPEAT on
        // every execution, re-probing (locking) the whole loop body
        // after it. An outer loop re-entering a long-bodied inner
        // loop whose EXIT LOOP sits near its top therefore paid
        // O(body) per outer iteration for a body that never runs,
        // all inside one process() call the stop flag cannot
        // interrupt. With the precomputed index it probes nothing.
        use crate::command::StructureIndex;
        const BODY: usize = 512;
        let host = MockHost;
        let settings = Settings::default();
        let labels = HashMap::new();

        // REPEAT, EXIT LOOP, BODY rows, ENDREPEAT: repeated
        // executions (as an outer loop would cause) stay O(1).
        let probes = Arc::new(AtomicUsize::new(0));
        let mut commands = vec![
            counting_cmd(CommandKind::Repeat, &probes),
            counting_cmd(CommandKind::Other, &probes),
        ];
        commands.extend((0..BODY).map(|_| counting_cmd(CommandKind::Other, &probes)));
        commands.push(counting_cmd(CommandKind::EndRepeat, &probes));
        let last = commands.len() - 1;
        let index = StructureIndex::build(&commands);
        let mut repeaters: Vec<RepeatState> = Vec::new();
        let mut playback = MockPlayback {
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        };
        let mut cx = ctx(
            1,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        cx.structure = Some(&index);
        probes.store(0, Ordering::Relaxed);
        for _ in 0..64 {
            cx.repeaters.push(RepeatState {
                nested_prefix: true,
                ..RepeatState::new(0, 3)
            });
            assert_eq!(ExitLoopCommand.process(&mut cx), Some(last));
            assert!(cx.repeaters.is_empty());
        }
        assert_eq!(probes.load(Ordering::Relaxed), 0);

        // Malformed/crossing shapes keep the scan's semantics with
        // the index: (kinds, EXIT LOOP row, active REPEAT rows)
        // -> (jump target, surviving REPEAT rows).
        let run = |kinds: &[CommandKind], at: usize, active: &[usize]| {
            let commands: Vec<SharedCommand> = kinds.iter().map(|&k| cmd(k)).collect();
            let index = StructureIndex::build(&commands);
            let mut repeaters: Vec<RepeatState> = active
                .iter()
                .map(|&i| RepeatState {
                    nested_prefix: true,
                    ..RepeatState::new(i, 3)
                })
                .collect();
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut cx = ctx(
                at,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            cx.structure = Some(&index);
            let target = ExitLoopCommand.process(&mut cx);
            let surviving: Vec<usize> = cx.repeaters.iter().map(|r| r.command_index).collect();
            (target, surviving)
        };
        use CommandKind::{Else, EndIf, EndRepeat, If, Other, Repeat};
        // Jumped into the inner body (inner REPEAT never executed):
        // lands on the INNER ENDREPEAT and keeps the outer repeater,
        // whose own ENDREPEAT is further ahead.
        assert_eq!(
            run(
                &[Repeat, Repeat, Other, EndRepeat, Other, EndRepeat],
                2,
                &[0]
            ),
            (Some(3), vec![0])
        );
        // Nested pairs after the EXIT LOOP are skipped whole.
        assert_eq!(
            run(
                &[Other, Repeat, Repeat, EndRepeat, EndRepeat, EndRepeat],
                0,
                &[1]
            ),
            (Some(5), vec![])
        );
        // Crossing IF structure is invisible to the scan.
        assert_eq!(
            run(&[Repeat, If, Other, EndIf, EndRepeat], 2, &[0]),
            (Some(4), vec![])
        );
        assert_eq!(
            run(&[If, Repeat, Other, EndRepeat, Else, EndIf], 2, &[1]),
            (Some(3), vec![])
        );
        // Outside any loop with only a later matched pair ahead: no
        // depth-0 ENDREPEAT, so it truncates to the last row and
        // pops nothing (and does not panic on the empty stack).
        assert_eq!(
            run(&[Other, Repeat, Other, EndRepeat], 0, &[]),
            (Some(3), vec![])
        );
        // Unterminated enclosing loop: same truncation, repeater kept.
        assert_eq!(run(&[Repeat, Other, Other], 1, &[0]), (Some(2), vec![0]));
    }

    #[test]
    fn exit_loop_stray_endrepeat_with_index_reports_error_on_empty_stack() {
        // EXIT LOOP outside any loop but with a stray ENDREPEAT
        // ahead finds that ENDREPEAT while no repeater is active
        // (also reached by jumping into a loop body whose REPEAT
        // never executed). Playback must report the error and
        // continue at the next command — the same user-visible
        // outcome the engine's panic catch produced — without
        // panicking: a caught panic still prints to stderr, and
        // direct process() callers have no catch at all. The index
        // must not turn this into the truncation path either.
        use crate::command::StructureIndex;

        struct RecordingPlayback {
            messages: Mutex<Vec<String>>,
        }
        impl PlaybackHost for RecordingPlayback {
            fn is_stopped(&self) -> bool {
                false
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
            fn show_message(&self, text: &str) {
                self.messages.lock().unwrap().push(text.to_string());
            }
        }

        let commands = vec![cmd(CommandKind::Other), cmd(CommandKind::EndRepeat)];
        let index = StructureIndex::build(&commands);
        let labels = HashMap::new();
        let mut repeaters = Vec::new();
        let host = MockHost;
        let mut playback = RecordingPlayback {
            messages: Mutex::new(Vec::new()),
        };
        let settings = Settings::default();
        let mut cx = ctx(
            0,
            &commands,
            &labels,
            &mut repeaters,
            &host,
            &mut playback,
            &settings,
        );
        cx.structure = Some(&index);
        assert_eq!(ExitLoopCommand.process(&mut cx), None);
        assert!(repeaters.is_empty());
        assert_eq!(
            playback.messages.lock().unwrap().as_slice(),
            ["Error executing command 'EXIT LOOP':\nStack empty."]
        );
    }

    /// Deterministic LCG for the property tests below.
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }

    #[test]
    fn goto_matches_reference_pop_semantics_on_random_stacks() {
        // Property: GOTO's pop set must equal the reference
        // semantics (pop from the top until a containing loop,
        // removing every same-REPEAT sibling of a popped entry)
        // for crossing, duplicate and unterminated shapes alike.
        // `nested_prefix` is set only where the prefix really is
        // properly nested, which is the flag's contract.
        use crate::command::StructureIndex;
        use CommandKind::{EndRepeat, Label, Other, Repeat};
        let host = MockHost;
        let settings = Settings::default();
        let mut rng = 0x5eed_u64;
        for _case in 0..400 {
            let n = 4 + (lcg(&mut rng) % 20) as usize;
            let mut kinds: Vec<CommandKind> = (0..n)
                .map(|_| match lcg(&mut rng) % 5 {
                    0 => Repeat,
                    1 => EndRepeat,
                    _ => Other,
                })
                .collect();
            kinds[n - 1] = Label;
            let commands: Vec<SharedCommand> = kinds.iter().map(|&k| cmd(k)).collect();
            let index = StructureIndex::build(&commands);
            let repeat_rows: Vec<usize> = (0..n).filter(|&i| kinds[i] == Repeat).collect();
            let depth = (lcg(&mut rng) % 8) as usize;
            let mut stack: Vec<RepeatState> = Vec::new();
            for d in 0..depth {
                if repeat_rows.is_empty() {
                    break;
                }
                let row = repeat_rows[(lcg(&mut rng) as usize) % repeat_rows.len()];
                // Properly nested prefix so far, and this entry
                // strictly inside the previous one?
                let nested = stack.iter().all(|r: &RepeatState| r.nested_prefix)
                    && match stack.last() {
                        None => true,
                        Some(top) => {
                            top.command_index < row
                                && match (
                                    index.repeat_end(top.command_index),
                                    index.repeat_end(row),
                                ) {
                                    (Some(None), Some(_)) => true,
                                    (Some(Some(top_end)), Some(Some(end))) => end < top_end,
                                    _ => false,
                                }
                        }
                    };
                stack.push(RepeatState {
                    iteration: d as i64,
                    nested_prefix: nested,
                    ..RepeatState::new(row, 3)
                });
            }
            let target = (lcg(&mut rng) as usize) % n;
            let labels = HashMap::from([("t".to_string(), target)]);
            // Reference semantics.
            let leaves = |row: usize| {
                target < row || matches!(index.repeat_end(row), Some(Some(end)) if end < target)
            };
            let mut popped: std::collections::HashSet<usize> = std::collections::HashSet::new();
            for r in stack.iter().rev() {
                if popped.contains(&r.command_index) {
                    continue;
                }
                if !leaves(r.command_index) {
                    break;
                }
                popped.insert(r.command_index);
            }
            let expected: Vec<(usize, i64)> = stack
                .iter()
                .filter(|r| !popped.contains(&r.command_index))
                .map(|r| (r.command_index, r.iteration))
                .collect();

            let mut repeaters = stack;
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut cx = ctx(
                n - 1,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            cx.structure = Some(&index);
            assert_eq!(
                GotoCommand {
                    label_name: "t".into()
                }
                .process(&mut cx),
                Some(target)
            );
            let got: Vec<(usize, i64)> = repeaters
                .iter()
                .map(|r| (r.command_index, r.iteration))
                .collect();
            assert_eq!(got, expected, "kinds {kinds:?} target {target}");
        }
    }

    #[test]
    fn playback_stack_stays_properly_nested_on_random_structure() {
        // Invariant pin: starting from an empty stack, every
        // transition real playback can make (REPEAT push,
        // ENDREPEAT iterate/pop, GOTO, IF/ELSE skip, EXIT LOOP)
        // keeps the repeater stack properly nested — indices
        // strictly increasing, matching ENDREPEATs non-increasing,
        // every `nested_prefix` verified. Crossing/duplicate
        // entries (and the general linear scans kept for them)
        // are therefore unreachable from playback; they only
        // serve hand-built states. Matching pairs are always
        // nested-or-disjoint, and every jump pops the loops it
        // leaves, so no transition can create a crossing entry.
        use crate::command::StructureIndex;
        use crate::commands_wait::RepeatCommand;
        use CommandKind::{Else, EndIf, EndRepeat, If, Label, Other, Repeat};
        let host = MockHost;
        let settings = Settings::default();
        let mut rng = 0x9e37_u64;
        for _case in 0..300 {
            let n = 6 + (lcg(&mut rng) % 26) as usize;
            let kinds: Vec<CommandKind> = (0..n)
                .map(|_| match lcg(&mut rng) % 9 {
                    0 => Repeat,
                    1 => EndRepeat,
                    2 => If,
                    3 => Else,
                    4 => EndIf,
                    5 => Label,
                    _ => Other,
                })
                .collect();
            let commands: Vec<SharedCommand> = kinds.iter().map(|&k| cmd(k)).collect();
            let index = StructureIndex::build(&commands);
            let label_rows: Vec<usize> = (0..n).filter(|&i| kinds[i] == Label).collect();
            let labels: HashMap<String, usize> = label_rows
                .iter()
                .enumerate()
                .map(|(j, &row)| (format!("l{j}"), row))
                .collect();
            let mut repeaters: Vec<RepeatState> = Vec::new();
            let mut pc = 0usize;
            for _step in 0..400 {
                if pc >= n {
                    break;
                }
                let mut playback = MockPlayback {
                    stopped: AtomicBool::new(false),
                    paused: AtomicBool::new(false),
                };
                let mut cx = ctx(
                    pc,
                    &commands,
                    &labels,
                    &mut repeaters,
                    &host,
                    &mut playback,
                    &settings,
                );
                cx.structure = Some(&index);
                // EXIT LOOP on an empty stack reports an error and
                // continues at the next command (no jump).
                let jump = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match kinds[pc] {
                        Repeat => {
                            let mut c = RepeatCommand::new();
                            c.repeat_count = 2;
                            c.process(&mut cx)
                        }
                        EndRepeat => EndRepeatCommand.process(&mut cx),
                        Else => ElseCommand.process(&mut cx),
                        If => {
                            if lcg(&mut rng) % 2 == 0 {
                                Some(skip_to_else_or_endif(&mut cx))
                            } else {
                                None
                            }
                        }
                        Label | Other => {
                            // Randomly turn filler rows into GOTO /
                            // EXIT LOOP so jumps into and out of
                            // bodies are exercised.
                            match lcg(&mut rng) % 4 {
                                0 if !label_rows.is_empty() => GotoCommand {
                                    label_name: format!(
                                        "l{}",
                                        (lcg(&mut rng) as usize) % label_rows.len()
                                    ),
                                }
                                .process(&mut cx),
                                1 => ExitLoopCommand.process(&mut cx),
                                _ => None,
                            }
                        }
                        _ => None,
                    }
                }))
                .unwrap_or(None);
                for w in repeaters.windows(2) {
                    assert!(w[0].nested_prefix && w[1].nested_prefix, "kinds {kinds:?}");
                    assert!(w[0].command_index < w[1].command_index, "kinds {kinds:?}");
                    let end = |r: &RepeatState| match index.repeat_end(r.command_index) {
                        Some(Some(end)) => end,
                        _ => usize::MAX,
                    };
                    assert!(end(&w[0]) >= end(&w[1]), "kinds {kinds:?}");
                }
                if let Some(top) = repeaters.last() {
                    assert!(top.nested_prefix, "kinds {kinds:?}");
                }
                pc = jump.map(|j| j + 1).unwrap_or(pc + 1);
            }
        }
    }

    #[test]
    fn goto_reentry_cycles_do_not_rescan_the_whole_stack() {
        // Regression: a GOTO that pops only the innermost of
        // DEPTH nested loops removed it with a `retain` over the
        // whole stack (plus a hash set), so a LABEL/GOTO cycle
        // re-entering that loop paid O(DEPTH) per cycle —
        // quadratic over DEPTH cycles, each inside one command.
        // Popped entries of a properly nested stack form a
        // suffix; removing them must be O(popped).
        use crate::command::StructureIndex;
        const DEPTH: usize = 20_000;
        const CYCLES: usize = 20_000;
        let host = MockHost;
        let settings = Settings::default();
        // REPEAT xDEPTH, GOTO@DEPTH, ENDREPEAT xDEPTH, LABEL out
        // (out sits after the innermost ENDREPEAT but inside the
        // next loop out, so each GOTO pops exactly one entry).
        let mut commands: Vec<SharedCommand> =
            (0..DEPTH).map(|_| cmd(CommandKind::Repeat)).collect();
        commands.push(cmd(CommandKind::Other));
        commands.extend((0..DEPTH).map(|_| cmd(CommandKind::EndRepeat)));
        commands.push(cmd(CommandKind::Label));
        let out = DEPTH + 2;
        let labels = HashMap::from([("out".to_string(), out)]);
        let index = StructureIndex::build(&commands);
        let mut repeaters: Vec<RepeatState> = (0..DEPTH)
            .map(|i| RepeatState {
                iteration: i as i64,
                nested_prefix: true,
                ..RepeatState::new(i, 3)
            })
            .collect();
        for _ in 0..CYCLES {
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut cx = ctx(
                DEPTH,
                &commands,
                &labels,
                &mut repeaters,
                &host,
                &mut playback,
                &settings,
            );
            cx.structure = Some(&index);
            assert_eq!(
                GotoCommand {
                    label_name: "out".into()
                }
                .process(&mut cx),
                Some(out)
            );
            assert_eq!(repeaters.len(), DEPTH - 1);
            assert_eq!(repeaters.last().unwrap().iteration, (DEPTH - 2) as i64);
            // Re-enter the innermost loop for the next cycle.
            repeaters.push(RepeatState {
                iteration: (DEPTH - 1) as i64,
                nested_prefix: true,
                ..RepeatState::new(DEPTH - 1, 3)
            });
        }
    }

    /// The precomputed `StructureIndex` plus the nested-prefix fast
    /// paths must be observationally identical to the general
    /// depth-counted scans (`structure: None`): same visited rows,
    /// same repeater stack (index/count/iteration) after every
    /// command, same stop state. Random small programs over the
    /// flow alphabet (REPEAT counts 0/1/2, ENDREPEAT, EXIT LOOP,
    /// IF ITERATION plain/MOD, ELSE, ENDIF, GOTO/LABEL,
    /// BREAKPOINT, other) cover the crossing/stray shapes the
    /// hand-written cases enumerate one at a time; a divergence
    /// here is a wrong iteration count or a stale repeater in
    /// real playback, which always runs with the index.
    #[test]
    fn structure_index_matches_general_scans_on_random_programs() {
        use crate::command::StructureIndex;
        use crate::commands_if::IfCurIterCommand;
        use crate::commands_wait::RepeatCommand;
        fn build(tokens: &[u8]) -> Vec<SharedCommand> {
            tokens
                .iter()
                .map(|&t| -> SharedCommand {
                    match t {
                        0 | 11 | 12 => {
                            let mut c = RepeatCommand::new();
                            c.repeat_count = match t {
                                0 => 2,
                                11 => 0,
                                _ => 1,
                            };
                            Arc::new(Mutex::new(c))
                        }
                        1 => Arc::new(Mutex::new(EndRepeatCommand)),
                        2 => Arc::new(Mutex::new(ExitLoopCommand)),
                        3 => Arc::new(Mutex::new(IfCurIterCommand {
                            iteration_number: 1,
                            mod_flag: false,
                        })),
                        4 => Arc::new(Mutex::new(ElseCommand)),
                        5 => Arc::new(Mutex::new(EndIfCommand)),
                        6 => Arc::new(Mutex::new(GotoCommand {
                            label_name: "L".into(),
                        })),
                        7 => Arc::new(Mutex::new(LabelCommand {
                            label_name: "L".into(),
                        })),
                        9 => Arc::new(Mutex::new(IfCurIterCommand {
                            iteration_number: 2,
                            mod_flag: true,
                        })),
                        10 => Arc::new(Mutex::new(BreakpointCommand)),
                        _ => cmd(CommandKind::Other),
                    }
                })
                .collect()
        }
        fn simulate(
            tokens: &[u8],
            with_structure: bool,
        ) -> Vec<(usize, Vec<(usize, i64, i64)>, bool)> {
            let commands = build(tokens);
            let labels: HashMap<String, usize> = tokens
                .iter()
                .position(|&t| t == 7)
                .map(|i| HashMap::from([("L".to_string(), i)]))
                .unwrap_or_default();
            let structure = StructureIndex::build(&commands);
            let host = MockHost;
            let settings = Settings::default();
            let mut playback = MockPlayback {
                stopped: AtomicBool::new(false),
                paused: AtomicBool::new(false),
            };
            let mut repeaters: Vec<RepeatState> = Vec::new();
            let mut trace = Vec::new();
            let mut curr = 0usize;
            for _ in 0..120 {
                if curr >= commands.len() {
                    break;
                }
                let jump = {
                    let mut cx = ctx(
                        curr,
                        &commands,
                        &labels,
                        &mut repeaters,
                        &host,
                        &mut playback,
                        &settings,
                    );
                    if with_structure {
                        cx.structure = Some(&structure);
                    }
                    let mut c = commands[curr].lock().unwrap();
                    c.process(&mut cx)
                };
                trace.push((
                    curr,
                    repeaters
                        .iter()
                        .map(|r| (r.command_index, r.repeat_count, r.iteration))
                        .collect(),
                    playback.stopped.load(Ordering::Relaxed),
                ));
                if playback.stopped.load(Ordering::Relaxed) {
                    break;
                }
                curr = jump.map_or(curr + 1, |j| j + 1);
            }
            trace
        }
        let mut state: u64 = 0x9e3779b97f4a7c15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..40_000u32 {
            let len = 1 + (next() % 9) as usize;
            let tokens: Vec<u8> = (0..len).map(|_| (next() % 13) as u8).collect();
            let a = simulate(&tokens, true);
            let b = simulate(&tokens, false);
            assert_eq!(a, b, "case {case} tokens {tokens:?}");
        }
    }
}
