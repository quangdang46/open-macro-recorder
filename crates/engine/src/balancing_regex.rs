//! Balancing-group evaluation for .NET regex patterns (internal notes
//! AC20 / DOC-4).
//!
//! Balancing groups (`(?<name1-name2>…)`, `(?<-name>…)`, and the
//! single-quote spellings) are stack manipulation over capture groups:
//! every capture group keeps a stack of its captures, a balancing group
//! pops the top capture off `name2`'s stack (the match backtracks when
//! that stack is empty) and, when `name1` is given, pushes onto `name1`
//! the interval between the popped capture and the balancing group —
//! from the end of the popped capture to the start of the balancing
//! group's own subexpression (Microsoft Learn, "Grouping Constructs in
//! Regular Expressions": "deletes the definition of *name2* and stores
//! the interval between *name2* and *name1* in *name1*. If no *name2*
//! group is defined, the match backtracks"). Neither the `regex` crate
//! nor `fancy-regex` can express that, so patterns using balancing
//! groups used to take the deterministic false branch in
//! [`crate::dotnet_regex`].
//!
//! This module is a small backtracking evaluator for exactly those
//! patterns. It is only ever reached when the pattern contains a
//! balancing group, a lookaround condition whose assertion captures
//! or backreferences (the `fancy-regex` conditional rewrite would
//! duplicate that assertion and renumber its captures),
//! character-class subtraction, an explicitly numbered group
//! definition (neither regex engine evaluates those two), a
//! multi-digit digit escape (`fancy-regex` reads every digit as a
//! backreference number, not .NET's octal-ambiguity rules), or
//! another construct only this evaluator implements (`(?n)`
//! explicit capture, `\Z`, `\e`, `\cX`, bare `\0`, a capture name
//! defined twice — see `dotnet_regex`); every
//! other pattern keeps the existing `regex`/`fancy-regex` routing
//! bit-for-bit. The evaluator covers the
//! constructs that plausibly surround a balancing group — literals,
//! character classes (incl. `\p{Is…}` block names and .NET class
//! subtraction `[a-z-[b]]`, nested included), anchors, greedy and
//! lazy quantifiers, alternation, capturing/named/non-capturing/atomic
//! groups, lookahead/lookbehind, backreferences, group and lookaround
//! conditionals (including a lookaround condition whose assertion
//! captures, which the `fancy-regex` rewrite cannot express), inline
//! `imnsx` options, and `(?#…)` comments — with .NET group numbering
//! (unnamed groups first, then named groups in definition order) and
//! .NET capture-stack semantics throughout (a repeated group pushes
//! every capture; backreferences and conditionals read the top of the
//! stack).
//!
//! Explicitly numbered group definitions (`(?<2>…)`, `(?'2'…)`)
//! evaluate too, including as a balancing group's push target
//! (`(?<2-1>…)`): unnamed groups are numbered first, named groups
//! take the first numbers after the unnamed and explicitly numbered
//! ones, and a reference to a number no group defines is invalid.
//! The explicit number itself is unbounded in .NET (a numeric group
//! name — `(?<10001>…)` is valid and `\k<10001>` / `\10001`
//! reference it), so capture stacks live in dense slots keyed by
//! group number instead of a vector sized by the largest number: a
//! sparse `(?<2147483647>…)` costs one slot, not two billion.
//! Multi-digit backreferences follow .NET's octal-ambiguity rules:
//! `\1`–`\9` are always backreferences, `\10` and greater are
//! backreferences when a group with that number is defined and
//! octal character escapes (up to three octal digits) otherwise,
//! and a multi-digit escape starting with `8`/`9` whose number no
//! group defines is a literal digit (Microsoft Learn,
//! "Backreference Constructs"). Inside a character class a digit
//! escape is never a backreference: `\0`–`\7` start an octal
//! character escape of up to three octal digits and `\8` / `\9`
//! are the literal digits, at either end of a range too.
//!
//! Constructs outside that subset report
//! [`BalancingError::Unsupported`] so the caller keeps the logged
//! deterministic-false behaviour — never a panic and never a guessed
//! match (no construct currently reports it). Patterns invalid in .NET too
//! (unbalanced parentheses, a balancing pop / backreference /
//! conditional naming a group the pattern never defines, a nested
//! quantifier, an unknown escape or property, …) report
//! [`BalancingError::Invalid`], preserving the established panic path
//! (C# throws `ArgumentException`; see ENG-9).
//!
//! Matching is bounded like the `fancy-regex` path: a 1,000,000-step
//! budget (and a recursion-depth guard for pathological inputs) logs
//! and reports no-match instead of hanging — .NET has no such limit,
//! so that is a bounded divergence of the same kind as the
//! `fancy-regex` backtrack limit. All call sites are single-shot
//! `is_match` over window titles / process names, so `\G` is `\A`
//! here for the same reason documented in [`crate::dotnet_regex`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use crate::unicode_blocks::{block_ranges, normalise_block_name};

/// Why a balancing-group pattern could not be compiled.
pub enum BalancingError {
    /// Valid .NET syntax this evaluator does not cover; the `&'static
    /// str` names the construct for the log line. Treat as no-match.
    Unsupported(&'static str),
    /// Invalid in .NET too; the message is kept for the panic message.
    Invalid(String),
}

type Pred = Box<dyn Fn(char) -> bool + Send + Sync>;

#[derive(Clone, Copy, PartialEq)]
enum Anchor {
    StartText,             // \A, \G (single-shot is_match from 0)
    EndText,               // \z
    EndTextOrFinalNewline, // \Z, $ without multiline
    LineStart,             // ^ with multiline
    LineEnd,               // $ with multiline
}

enum ClassItem {
    Char(char),
    Range(char, char),
    Pred(Pred),
}

struct ClassNode {
    negated: bool,
    case_i: bool,
    items: Vec<ClassItem>,
    /// .NET character-class subtraction (`[base-[excluded]]`): the
    /// excluded class, itself possibly negated or a nested
    /// subtraction. Subtraction is always the last element.
    subtract: Option<Box<ClassNode>>,
}

impl ClassNode {
    fn matches(&self, c: char) -> bool {
        let mut variants = [c, c, c];
        if self.case_i {
            // Simple fold, not the first char of the full lowercase
            // mapping: U+0130 lowercases to 'i' + combining dot, but
            // has no simple fold and must not match `[i]`. Likewise
            // only a single-char uppercase is a variant — the first
            // char of ß -> "SS" must not make `[s]` match ß.
            variants[1] = fold(c);
            let mut upper = c.to_uppercase();
            if let (Some(u), None) = (upper.next(), upper.next()) {
                variants[2] = u;
            }
        }
        let hit = self.items.iter().any(|item| {
            variants.iter().any(|&v| match item {
                ClassItem::Char(x) => v == *x,
                ClassItem::Range(lo, hi) => *lo <= v && v <= *hi,
                ClassItem::Pred(p) => p(v),
            }) || (self.case_i
                && match item {
                    // Fold both sides: `[ς]` must match Σ and `[σ]`
                    // must match ς — the lower/upper variants of
                    // the input alone never produce the other form.
                    ClassItem::Char(x) => fold(c) == fold(*x),
                    ClassItem::Range(lo, hi) => {
                        let (lo, hi) = (fold(*lo), fold(*hi));
                        lo <= hi && lo <= fold(c) && fold(c) <= hi
                    }
                    ClassItem::Pred(_) => false,
                })
        });
        // The base group may itself be negated (`[^0-9-[a]]` is
        // "not a digit, and not a"): subtraction removes the excluded
        // set from the base set, whichever form the base took.
        let base = hit != self.negated;
        base && self
            .subtract
            .as_ref()
            .map_or(true, |excluded| !excluded.matches(c))
    }
}

/// A capture definition: unnamed groups are numbered by appearance
/// (which is also their .NET group number, since unnamed groups are
/// numbered first); named groups resolve through the name table.
enum Cap {
    Unnamed(usize),
    Named(String),
    /// Explicitly numbered definition `(?<2>…)` / `(?'2'…)` (also a
    /// balancing push target `(?<2-1>…)`).
    Numbered(usize),
}

/// A reference to a group (backreference, conditional, balancing pop).
enum GroupRef {
    Number(usize),
    Named(String),
}

#[derive(Clone, Copy, PartialEq)]
enum LookKind {
    AheadPos,
    AheadNeg,
    BehindPos,
    BehindNeg,
}

enum Cond {
    Group(GroupRef),
    Look(LookKind, Box<Node>),
}

enum Node {
    Empty,
    Char(char, bool), // char, case-insensitive
    Any {
        dotall: bool,
    },
    Class(ClassNode),
    Anchor(Anchor),
    WordBoundary(bool), // true = \b, false = \B
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greedy: bool,
    },
    Capture {
        cap: Cap,
        node: Box<Node>,
    },
    Balancing {
        push: Option<Cap>,
        pop: GroupRef,
        node: Box<Node>,
    },
    Atomic(Box<Node>),
    Lookaround {
        kind: LookKind,
        node: Box<Node>,
    },
    Backref {
        group: GroupRef,
        case_i: bool,
    },
    Conditional {
        cond: Cond,
        yes: Box<Node>,
        no: Box<Node>,
    },
}

impl Node {
    /// Single-character nodes with no captures: repeats of these run
    /// iteratively instead of recursing once per character.
    fn single_char_matches(&self, c: char) -> Option<bool> {
        match self {
            Node::Char(x, case_i) => Some(char_eq(*x, c, *case_i)),
            Node::Any { dotall } => Some(*dotall || c != '\n'),
            Node::Class(class) => Some(class.matches(c)),
            _ => None,
        }
    }
}

fn fold(c: char) -> char {
    // The shared simple case folding, not plain lowercasing: the
    // plain form folded U+0130 to 'i' (no simple fold exists) and
    // left final sigma / long s / micro sign unmatched, so a
    // pattern routed to this evaluator disagreed with the plain
    // regex arm on the same title.
    crate::command::simple_fold_char(c)
}

fn char_eq(a: char, b: char, case_i: bool) -> bool {
    a == b || (case_i && fold(a) == fold(b))
}

fn is_word_char(c: char) -> bool {
    // Close to .NET \w (letters, marks, decimal digits, connector
    // punctuation); the \w class itself delegates to the regex crate.
    c.is_alphanumeric() || c == '_'
}

/// A compiled balancing-group pattern, ready for `is_match`.
pub struct BalancingRegex {
    /// The user's original pattern, for the step-limit warning.
    pattern: String,
    root: Node,
    /// Named group -> .NET group number (unnamed groups come first).
    named_ids: HashMap<String, usize>,
    /// .NET group number -> dense capture-stack slot (1-based; slot 0
    /// is unused). Explicit numbers may be sparse and huge, so the
    /// state vector is sized by the number of defined groups, never
    /// by the largest group number.
    slots: HashMap<usize, usize>,
    slot_count: usize,
}

impl BalancingRegex {
    pub fn compile(
        pattern: &str,
        case_insensitive: bool,
    ) -> Result<BalancingRegex, BalancingError> {
        // Two passes: whether a multi-digit digit escape (`\10001`)
        // is a backreference or an octal/literal escape depends on
        // the groups the whole pattern defines (Microsoft Learn,
        // "Backreference Constructs"), including definitions after
        // the escape, so the first pass only collects definitions
        // and the second resolves digit escapes against them.
        let definitions = Parser::new(pattern, None, case_insensitive).parse()?;
        let (named_ids, slots) = definitions.numbering();
        let defined: HashSet<usize> = slots.keys().copied().collect();
        let parser = Parser::new(pattern, Some(defined), case_insensitive).parse()?;
        // A pop / backreference / conditional naming a group the
        // pattern never defines is a parse error in .NET
        // ("Reference to undefined group name"), not a failed match.
        for r in &parser.refs {
            match r {
                GroupRef::Named(name) if !named_ids.contains_key(name) => {
                    return Err(BalancingError::Invalid(format!(
                        "reference to undefined group name '{name}'"
                    )));
                }
                GroupRef::Number(n) if !slots.contains_key(n) => {
                    return Err(BalancingError::Invalid(format!(
                        "reference to undefined group number {n}"
                    )));
                }
                _ => {}
            }
        }
        Ok(BalancingRegex {
            pattern: pattern.to_string(),
            root: parser.root,
            named_ids,
            slot_count: slots.len() + 1,
            slots,
        })
    }

    /// Single-shot unanchored search, like .NET `Regex.IsMatch`,
    /// with the step-limit warning routed to `warn` (GUI queue on
    /// playback, deduplicated stderr on `None`) — see
    /// [`crate::dotnet_regex::warn_regex_match_aborted`].
    pub fn is_match_warned(
        &self,
        text: &str,
        warn: crate::dotnet_regex::RegexWarningSink<'_>,
    ) -> bool {
        let matcher = Matcher {
            named_ids: &self.named_ids,
            slots: &self.slots,
            text: text.chars().collect(),
            steps: Cell::new(0),
            depth: Cell::new(0),
            aborted: Cell::new(false),
        };
        for start in 0..=matcher.text.len() {
            let state = vec![Vec::new(); self.slot_count];
            if matcher.run(&self.root, start, state, &|_, _, _| true) {
                return true;
            }
            if matcher.aborted.get() {
                crate::dotnet_regex::warn_regex_match_aborted(
                    warn,
                    &self.pattern,
                    "step/depth limit",
                );
                return false;
            }
        }
        false
    }

    /// [`Self::is_match_warned`] with the stderr-dedup surface.
    pub fn is_match(&self, text: &str) -> bool {
        self.is_match_warned(text, None)
    }
}

/// Capture stacks, indexed by group number (index 0 unused).
type State = Vec<Vec<(usize, usize)>>;

type Cont<'a> = dyn Fn(&Matcher, usize, State) -> bool + 'a;

const STEP_LIMIT: usize = 1_000_000;
const DEPTH_LIMIT: usize = 8_000;

struct Matcher<'a> {
    named_ids: &'a HashMap<String, usize>,
    slots: &'a HashMap<usize, usize>,
    text: Vec<char>,
    steps: Cell<usize>,
    depth: Cell<usize>,
    aborted: Cell<bool>,
}

impl Matcher<'_> {
    fn cap_id(&self, cap: &Cap) -> usize {
        match cap {
            Cap::Unnamed(n) | Cap::Numbered(n) => self.slots[n],
            Cap::Named(name) => self.slots[&self.named_ids[name]],
        }
    }

    fn ref_id(&self, group: &GroupRef) -> usize {
        match group {
            GroupRef::Number(n) => self.slots[n],
            GroupRef::Named(name) => self.slots[&self.named_ids[name]],
        }
    }

    /// Count one evaluation step; `false` when the step budget is
    /// exhausted (the match then aborts as no-match).
    fn tick(&self) -> bool {
        let steps = self.steps.get() + 1;
        self.steps.set(steps);
        if steps > STEP_LIMIT {
            self.aborted.set(true);
            return false;
        }
        true
    }

    fn run(&self, node: &Node, pos: usize, state: State, k: &Cont) -> bool {
        if !self.tick() || self.depth.get() > DEPTH_LIMIT {
            self.aborted.set(true);
            return false;
        }
        self.depth.set(self.depth.get() + 1);
        let result = self.run_inner(node, pos, state, k);
        self.depth.set(self.depth.get() - 1);
        result
    }

    fn anchor_ok(&self, anchor: Anchor, pos: usize) -> bool {
        let len = self.text.len();
        match anchor {
            Anchor::StartText => pos == 0,
            Anchor::EndText => pos == len,
            Anchor::EndTextOrFinalNewline => {
                pos == len || (pos + 1 == len && self.text[pos] == '\n')
            }
            Anchor::LineStart => pos == 0 || self.text[pos - 1] == '\n',
            Anchor::LineEnd => pos == len || self.text[pos] == '\n',
        }
    }

    fn run_seq(
        &self,
        nodes: &[Node],
        mut idx: usize,
        mut pos: usize,
        state: State,
        k: &Cont,
    ) -> bool {
        // Deterministic single-step nodes (literal, class, anchor,
        // boundary) have exactly one way to match and change no
        // captures, so a run of them iterates instead of recursing
        // once per node: a long literal sequence is not deep nesting
        // and must neither trip the depth bound nor grow the call
        // stack per character. Each still counts as a step.
        loop {
            if idx == nodes.len() {
                return k(self, pos, state);
            }
            let next = match &nodes[idx] {
                Node::Empty => Some(Some(pos)),
                Node::Char(c, case_i) => Some(
                    (pos < self.text.len() && char_eq(*c, self.text[pos], *case_i))
                        .then_some(pos + 1),
                ),
                Node::Any { dotall } => Some(
                    (pos < self.text.len() && (*dotall || self.text[pos] != '\n'))
                        .then_some(pos + 1),
                ),
                Node::Class(class) => Some(
                    (pos < self.text.len() && class.matches(self.text[pos])).then_some(pos + 1),
                ),
                Node::Anchor(anchor) => Some(self.anchor_ok(*anchor, pos).then_some(pos)),
                Node::WordBoundary(want) => {
                    let before = pos > 0 && is_word_char(self.text[pos - 1]);
                    let after = pos < self.text.len() && is_word_char(self.text[pos]);
                    Some(((before != after) == *want).then_some(pos))
                }
                _ => None,
            };
            match next {
                Some(Some(p)) => {
                    if !self.tick() {
                        return false;
                    }
                    pos = p;
                    idx += 1;
                }
                Some(None) => return false,
                None => break,
            }
        }
        self.run(&nodes[idx], pos, state, &|m, p, s| {
            m.run_seq(nodes, idx + 1, p, s, k)
        })
    }

    /// First way `node` matches at `pos` (any end position), for
    /// atomic groups, negative lookaround and lookaround conditions.
    fn first_match(&self, node: &Node, pos: usize, state: State) -> Option<(usize, State)> {
        let found: RefCell<Option<(usize, State)>> = RefCell::new(None);
        self.run(node, pos, state, &|_, p, s| {
            *found.borrow_mut() = Some((p, s));
            true
        });
        found.into_inner()
    }

    /// First way `node` matches ending exactly at `pos` (lookbehind),
    /// trying start positions left to right.
    fn first_match_ending_at(&self, node: &Node, pos: usize, state: &State) -> Option<State> {
        for start in 0..=pos {
            let found: RefCell<Option<State>> = RefCell::new(None);
            self.run(node, start, state.clone(), &|_, p, s| {
                if p == pos {
                    *found.borrow_mut() = Some(s);
                    true
                } else {
                    false
                }
            });
            if let Some(s) = found.into_inner() {
                return Some(s);
            }
            if self.aborted.get() {
                return None;
            }
        }
        None
    }

    fn run_repeat(
        &self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        count: u32,
        pos: usize,
        state: State,
        k: &Cont,
    ) -> bool {
        // Iterative fast path for single-character repeats ([^()]*,
        // \w+, …): no captures can change, so try the counts in
        // greedy/lazy order directly.
        if count == 0 && node.single_char_matches('\0').is_some() {
            let limit = max.unwrap_or(u32::MAX);
            let mut available = 0u32;
            while available < limit
                && pos + (available as usize) < self.text.len()
                && node
                    .single_char_matches(self.text[pos + available as usize])
                    .unwrap_or(false)
            {
                available += 1;
            }
            if available < min {
                return false;
            }
            let counts: Vec<u32> = if greedy {
                (min..=available).rev().collect()
            } else {
                (min..=available).collect()
            };
            for n in counts {
                if k(self, pos + n as usize, state.clone()) {
                    return true;
                }
                if self.aborted.get() {
                    return false;
                }
            }
            return false;
        }
        let iterate = |m: &Matcher, state: State| -> bool {
            m.run(node, pos, state, &|m, p2, s2| {
                if p2 == pos {
                    // Empty iteration: .NET stops looping here (the
                    // progress check), except that an exact/minimum
                    // count still executes the group that many times
                    // — observable through capture stacks.
                    if count + 1 < min {
                        m.run_repeat(node, min, max, greedy, count + 1, p2, s2, k)
                    } else {
                        k(m, p2, s2)
                    }
                } else {
                    m.run_repeat(node, min, max, greedy, count + 1, p2, s2, k)
                }
            })
        };
        if greedy {
            if max.map_or(true, |mx| count < mx) && iterate(self, state.clone()) {
                return true;
            }
            count >= min && k(self, pos, state)
        } else {
            if count >= min && k(self, pos, state.clone()) {
                return true;
            }
            max.map_or(true, |mx| count < mx) && iterate(self, state)
        }
    }

    fn run_inner(&self, node: &Node, pos: usize, state: State, k: &Cont) -> bool {
        match node {
            Node::Empty => k(self, pos, state),
            Node::Char(c, case_i) => {
                pos < self.text.len()
                    && char_eq(*c, self.text[pos], *case_i)
                    && k(self, pos + 1, state)
            }
            Node::Any { dotall } => {
                pos < self.text.len()
                    && (*dotall || self.text[pos] != '\n')
                    && k(self, pos + 1, state)
            }
            Node::Class(class) => {
                pos < self.text.len() && class.matches(self.text[pos]) && k(self, pos + 1, state)
            }
            Node::Anchor(anchor) => self.anchor_ok(*anchor, pos) && k(self, pos, state),
            Node::WordBoundary(want) => {
                let before = pos > 0 && is_word_char(self.text[pos - 1]);
                let after = pos < self.text.len() && is_word_char(self.text[pos]);
                (before != after) == *want && k(self, pos, state)
            }
            Node::Seq(nodes) => self.run_seq(nodes, 0, pos, state, k),
            Node::Alt(branches) => branches.iter().any(|b| self.run(b, pos, state.clone(), k)),
            Node::Repeat {
                node,
                min,
                max,
                greedy,
            } => self.run_repeat(node, *min, *max, *greedy, 0, pos, state, k),
            Node::Capture { cap, node } => {
                let id = self.cap_id(cap);
                self.run(node, pos, state, &|m, p2, mut s2| {
                    s2[id].push((pos, p2));
                    k(m, p2, s2)
                })
            }
            Node::Balancing { push, pop, node } => {
                let pop_id = self.ref_id(pop);
                let push_id = push.as_ref().map(|cap| self.cap_id(cap));
                self.run(node, pos, state, &|m, p2, mut s2| {
                    // The subexpression has matched; now pop. An empty
                    // stack backtracks into the subexpression's other
                    // alternatives, exactly as .NET does.
                    let Some((_, popped_end)) = s2[pop_id].pop() else {
                        return false;
                    };
                    if let Some(push_id) = push_id {
                        // Interval between the popped capture and this
                        // group: end of the popped capture to the
                        // start of this subexpression. (Clamped to
                        // empty for pathological overlaps, where the
                        // popped capture ends after this group starts.)
                        s2[push_id].push((popped_end.min(pos), pos));
                    }
                    k(m, p2, s2)
                })
            }
            Node::Atomic(node) => match self.first_match(node, pos, state) {
                Some((p2, s2)) => k(self, p2, s2),
                None => false,
            },
            Node::Lookaround { kind, node } => match kind {
                // Positive lookahead captures persist and the engine
                // backtracks into the assertion if the continuation
                // fails, as .NET does.
                LookKind::AheadPos => self.run(node, pos, state, &|m, _, s2| k(m, pos, s2)),
                LookKind::AheadNeg => {
                    self.first_match(node, pos, state.clone()).is_none() && k(self, pos, state)
                }
                LookKind::BehindPos => {
                    for start in 0..=pos {
                        if self.run(node, start, state.clone(), &|m, p2, s2| {
                            p2 == pos && k(m, pos, s2)
                        }) {
                            return true;
                        }
                        if self.aborted.get() {
                            return false;
                        }
                    }
                    false
                }
                LookKind::BehindNeg => {
                    self.first_match_ending_at(node, pos, &state).is_none() && k(self, pos, state)
                }
            },
            Node::Backref { group, case_i } => {
                let id = self.ref_id(group);
                let Some(&(start, end)) = state[id].last() else {
                    return false;
                };
                let len = end - start;
                if pos + len > self.text.len() {
                    return false;
                }
                let ok =
                    (0..len).all(|i| char_eq(self.text[start + i], self.text[pos + i], *case_i));
                ok && k(self, pos + len, state)
            }
            Node::Conditional { cond, yes, no } => match cond {
                Cond::Group(group) => {
                    let id = self.ref_id(group);
                    if state[id].is_empty() {
                        self.run(no, pos, state, k)
                    } else {
                        self.run(yes, pos, state, k)
                    }
                }
                Cond::Look(kind, inner) => match kind {
                    // .NET lookaround is not atomic: a failing
                    // yes-branch backtracks into a positive assertion
                    // for its next way of matching (e.g. a shorter
                    // capture), exactly as a plain positive lookaround
                    // backtracks into its assertion. But once the
                    // assertion has matched in any way, only the
                    // yes-branch is ever tried — never the no-branch.
                    // Captures made by the assertion persist into the
                    // yes-branch.
                    LookKind::AheadPos => {
                        let matched = Cell::new(false);
                        let ok = self.run(inner, pos, state.clone(), &|m, _, s2| {
                            matched.set(true);
                            m.run(yes, pos, s2, k)
                        });
                        ok || (!matched.get() && !self.aborted.get() && self.run(no, pos, state, k))
                    }
                    LookKind::BehindPos => {
                        let matched = Cell::new(false);
                        for start in 0..=pos {
                            if self.run(inner, start, state.clone(), &|m, p2, s2| {
                                p2 == pos && {
                                    matched.set(true);
                                    m.run(yes, pos, s2, k)
                                }
                            }) {
                                return true;
                            }
                            if self.aborted.get() {
                                return false;
                            }
                        }
                        !matched.get() && self.run(no, pos, state, k)
                    }
                    // A negative assertion succeeds exactly when the
                    // inner pattern cannot match; there is nothing to
                    // backtrack into, and its captures do not persist.
                    LookKind::AheadNeg => {
                        if self.first_match(inner, pos, state.clone()).is_none() {
                            self.run(yes, pos, state, k)
                        } else {
                            self.run(no, pos, state, k)
                        }
                    }
                    LookKind::BehindNeg => {
                        if self.first_match_ending_at(inner, pos, &state).is_none() {
                            self.run(yes, pos, state, k)
                        } else {
                            self.run(no, pos, state, k)
                        }
                    }
                },
            },
        }
    }
}

#[derive(Clone, Copy)]
struct Flags {
    i: bool,
    m: bool,
    s: bool,
    x: bool,
    n: bool,
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    unnamed_count: usize,
    named_defs: Vec<String>,
    explicit_numbers: Vec<usize>,
    refs: Vec<GroupRef>,
    /// Group numbers the whole pattern defines, when known (second
    /// pass): resolves multi-digit digit escapes. `None` on the
    /// definition-collecting first pass.
    defined_numbers: Option<HashSet<usize>>,
    case_insensitive: bool,
    /// Current group / class-subtraction nesting depth, bounded by
    /// [`MAX_PARSE_DEPTH`] so a pathological pattern reports
    /// invalid instead of overflowing the stack in the recursive
    /// parser (and in dropping the resulting node tree).
    depth: usize,
}

/// Deepest group / class-subtraction nesting the parser accepts.
/// Far past any real title pattern, and matched to the `regex`
/// crate's own nest limit (250) so the recursive parser, evaluator
/// and node-tree drop all stay well inside a default 2 MiB thread
/// stack; past it the pattern is invalid here rather than a
/// stack-overflow abort of the whole playback.
const MAX_PARSE_DEPTH: usize = 250;

/// A parsed pattern plus the group definitions it collected.
struct Parsed {
    root: Node,
    unnamed_count: usize,
    named_defs: Vec<String>,
    explicit_numbers: Vec<usize>,
    refs: Vec<GroupRef>,
}

impl Parsed {
    /// .NET group numbering (unnamed groups first, then named groups
    /// in definition order, taking the first numbers after the
    /// unnamed and explicitly numbered groups) plus the dense
    /// capture-stack slot for every defined group number. Numbers a
    /// group actually defines: the unnamed range, the explicitly
    /// numbered definitions (which may be sparse — `(?<3>a)` defines
    /// no group 1), and the named groups' numbers.
    fn numbering(&self) -> (HashMap<String, usize>, HashMap<usize, usize>) {
        let explicit_max = self.explicit_numbers.iter().copied().max().unwrap_or(0);
        let mut named_ids = HashMap::new();
        for name in &self.named_defs {
            let id = self.unnamed_count.max(explicit_max) + named_ids.len() + 1;
            named_ids.insert(name.clone(), id);
        }
        let mut slots: HashMap<usize, usize> = HashMap::new();
        let add = |n: usize, slots: &mut HashMap<usize, usize>| {
            let next = slots.len() + 1;
            slots.entry(n).or_insert(next);
        };
        for n in 1..=self.unnamed_count {
            add(n, &mut slots);
        }
        for &n in &self.explicit_numbers {
            add(n, &mut slots);
        }
        for &id in named_ids.values() {
            add(id, &mut slots);
        }
        (named_ids, slots)
    }
}

fn invalid(message: impl Into<String>) -> BalancingError {
    BalancingError::Invalid(message.into())
}

/// .NET group names: a letter or `_` first (Unicode letters allowed),
/// then letters, digits or `_`.
fn valid_name(name: &str) -> bool {
    let mut it = name.chars();
    match it.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    it.all(|c| c.is_alphanumeric() || c == '_')
}

impl Parser {
    fn new(
        pattern: &str,
        defined_numbers: Option<HashSet<usize>>,
        case_insensitive: bool,
    ) -> Parser {
        Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            unnamed_count: 0,
            named_defs: Vec::new(),
            explicit_numbers: Vec::new(),
            refs: Vec::new(),
            defined_numbers,
            case_insensitive,
            depth: 0,
        }
    }

    fn parse(mut self) -> Result<Parsed, BalancingError> {
        let mut flags = Flags {
            i: self.case_insensitive,
            m: false,
            s: false,
            x: false,
            n: false,
        };
        let root = self.parse_alt(&mut flags)?;
        if self.pos != self.chars.len() {
            return Err(BalancingError::Invalid(format!(
                "unbalanced parenthesis at offset {}",
                self.pos
            )));
        }
        Ok(Parsed {
            root,
            unnamed_count: self.unnamed_count,
            named_defs: self.named_defs,
            explicit_numbers: self.explicit_numbers,
            refs: self.refs,
        })
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn expect(&mut self, c: char) -> Result<(), BalancingError> {
        if self.bump() == Some(c) {
            Ok(())
        } else {
            Err(invalid(format!("expected '{c}' at offset {}", self.pos)))
        }
    }

    fn define_named(&mut self, name: &str) {
        if !self.named_defs.iter().any(|n| n == name) {
            self.named_defs.push(name.to_string());
        }
    }

    /// Register an explicitly numbered definition `(?<n>…)`. Group 0
    /// is the whole match and cannot be redefined (.NET throws).
    /// Any other number evaluates, however sparse: capture stacks
    /// are dense slots keyed by number, so a huge `n` allocates
    /// nothing. The only bound is .NET's own — group numbers are
    /// `Int32`, so a numeric name past `i32::MAX` is not a group
    /// number .NET can assign and stays invalid.
    fn define_numbered(&mut self, n: usize) -> Result<(), BalancingError> {
        if n == 0 {
            return Err(invalid("capture number cannot be zero"));
        }
        if n > i32::MAX as usize {
            return Err(invalid("capture number too large"));
        }
        if !self.explicit_numbers.contains(&n) {
            self.explicit_numbers.push(n);
        }
        Ok(())
    }

    /// In `x` mode, whitespace and `#` comments between tokens are
    /// ignored (never inside a character class).
    fn skip_x_space(&mut self, flags: &Flags) {
        if !flags.x {
            return;
        }
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.pos += 1;
                }
                Some('#') => {
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    /// Alternation up to `)` or end of pattern. Flag directives mutate
    /// `flags` for the remainder of the enclosing group, across `|`.
    fn parse_alt(&mut self, flags: &mut Flags) -> Result<Node, BalancingError> {
        let mut branches = vec![self.parse_seq(flags)?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_seq(flags)?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Node::Alt(branches))
        }
    }

    fn parse_seq(&mut self, flags: &mut Flags) -> Result<Node, BalancingError> {
        let mut nodes = Vec::new();
        loop {
            self.skip_x_space(flags);
            match self.peek() {
                None | Some('|') | Some(')') => break,
                _ => {}
            }
            // Inline option directive `(?imnsx-…)`: applies to the
            // rest of the enclosing group, matches nothing itself.
            if self.peek() == Some('(')
                && self.peek_at(1) == Some('?')
                && self.try_parse_flag_directive(flags)?
            {
                continue;
            }
            let atom = self.parse_atom(flags)?;
            self.skip_x_space(flags);
            let atom = self.parse_quantifier(atom)?;
            nodes.push(atom);
        }
        match nodes.len() {
            0 => Ok(Node::Empty),
            1 => Ok(nodes.pop().unwrap()),
            _ => Ok(Node::Seq(nodes)),
        }
    }

    /// If the upcoming `(?…` is a flag directive `(?flags)` (not a
    /// scoped group `(?flags:…)`), consume it, apply it, return true.
    fn try_parse_flag_directive(&mut self, flags: &mut Flags) -> Result<bool, BalancingError> {
        let mut j = self.pos + 2;
        let mut negate = false;
        let mut seen = false;
        let mut new_flags = *flags;
        while j < self.chars.len() {
            match self.chars[j] {
                'i' | 'm' | 's' | 'x' | 'n' => {
                    seen = true;
                    let value = !negate;
                    match self.chars[j] {
                        'i' => new_flags.i = value,
                        'm' => new_flags.m = value,
                        's' => new_flags.s = value,
                        'x' => new_flags.x = value,
                        _ => new_flags.n = value,
                    }
                    j += 1;
                }
                '-' if !negate => {
                    negate = true;
                    j += 1;
                }
                ')' if seen => {
                    self.pos = j + 1;
                    *flags = new_flags;
                    return Ok(true);
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    fn parse_quantifier(&mut self, atom: Node) -> Result<Node, BalancingError> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('{') => match self.try_parse_brace_quantifier() {
                Some(bounds) => bounds?,
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        let greedy = if self.peek() == Some('?') {
            self.pos += 1;
            false
        } else {
            true
        };
        // A second quantifier is a nested-quantifier error in .NET
        // (there are no possessive quantifiers; `(?>…)` is the tool).
        match self.peek() {
            Some('*') | Some('+') | Some('?') => {
                return Err(invalid(format!("nested quantifier at offset {}", self.pos)));
            }
            Some('{') => {
                let save = self.pos;
                if self.try_parse_brace_quantifier().is_some() {
                    return Err(invalid(format!("nested quantifier at offset {save}")));
                }
                self.pos = save;
            }
            _ => {}
        }
        Ok(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    /// `{n}` / `{n,}` / `{n,m}` at the cursor; `None` (cursor
    /// unmoved) when the `{` does not start a valid quantifier — .NET
    /// then treats it as a literal.
    fn try_parse_brace_quantifier(&mut self) -> Option<Result<(u32, Option<u32>), BalancingError>> {
        let mut j = self.pos + 1;
        let mut min_text = String::new();
        while j < self.chars.len() && self.chars[j].is_ascii_digit() {
            min_text.push(self.chars[j]);
            j += 1;
        }
        if min_text.is_empty() {
            return None;
        }
        let min: u32 = min_text.parse().ok()?;
        if j < self.chars.len() && self.chars[j] == '}' {
            self.pos = j + 1;
            return Some(Ok((min, Some(min))));
        }
        if j >= self.chars.len() || self.chars[j] != ',' {
            return None;
        }
        j += 1;
        let mut max_text = String::new();
        while j < self.chars.len() && self.chars[j].is_ascii_digit() {
            max_text.push(self.chars[j]);
            j += 1;
        }
        if j >= self.chars.len() || self.chars[j] != '}' {
            return None;
        }
        self.pos = j + 1;
        if max_text.is_empty() {
            return Some(Ok((min, None)));
        }
        let max: u32 = max_text.parse().ok()?;
        if max < min {
            return Some(Err(invalid("quantifier range in reverse order")));
        }
        Some(Ok((min, Some(max))))
    }

    fn parse_atom(&mut self, flags: &mut Flags) -> Result<Node, BalancingError> {
        let c = self
            .bump()
            .ok_or_else(|| invalid("unexpected end of pattern"))?;
        match c {
            '(' => self.parse_group(flags),
            '[' => self.parse_class(flags),
            '.' => Ok(Node::Any { dotall: flags.s }),
            '^' => Ok(Node::Anchor(if flags.m {
                Anchor::LineStart
            } else {
                Anchor::StartText
            })),
            '$' => Ok(Node::Anchor(if flags.m {
                Anchor::LineEnd
            } else {
                Anchor::EndTextOrFinalNewline
            })),
            '\\' => self.parse_escape(flags),
            '*' | '+' | '?' => Err(invalid(format!(
                "quantifier following nothing at offset {}",
                self.pos - 1
            ))),
            _ => Ok(Node::Char(c, flags.i)),
        }
    }

    /// Parse the inside of a group and its closing `)`.
    fn parse_group_body(&mut self, flags: &Flags) -> Result<Node, BalancingError> {
        let mut inner_flags = *flags;
        let node = self.parse_alt(&mut inner_flags)?;
        self.expect(')')?;
        Ok(node)
    }

    fn parse_group(&mut self, flags: &mut Flags) -> Result<Node, BalancingError> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err(invalid("group nesting too deep"));
        }
        let result = self.parse_group_inner(flags);
        self.depth -= 1;
        result
    }

    fn parse_group_inner(&mut self, flags: &mut Flags) -> Result<Node, BalancingError> {
        // Cursor is just past '('.
        if self.peek() != Some('?') {
            if flags.n {
                return self.parse_group_body(flags);
            }
            self.unnamed_count += 1;
            let cap = Cap::Unnamed(self.unnamed_count);
            let node = self.parse_group_body(flags)?;
            return Ok(Node::Capture {
                cap,
                node: Box::new(node),
            });
        }
        self.pos += 1; // '?'
        let c = self
            .bump()
            .ok_or_else(|| invalid("unterminated group construct"))?;
        match c {
            ':' => self.parse_group_body(flags),
            '=' => Ok(Node::Lookaround {
                kind: LookKind::AheadPos,
                node: Box::new(self.parse_group_body(flags)?),
            }),
            '!' => Ok(Node::Lookaround {
                kind: LookKind::AheadNeg,
                node: Box::new(self.parse_group_body(flags)?),
            }),
            '>' => Ok(Node::Atomic(Box::new(self.parse_group_body(flags)?))),
            '#' => {
                // (?#comment) ends at the first ')'.
                while let Some(ch) = self.bump() {
                    if ch == ')' {
                        return Ok(Node::Empty);
                    }
                }
                Err(invalid("unterminated comment"))
            }
            '<' => {
                if matches!(self.peek(), Some('=') | Some('!')) {
                    let kind = if self.bump() == Some('=') {
                        LookKind::BehindPos
                    } else {
                        LookKind::BehindNeg
                    };
                    return Ok(Node::Lookaround {
                        kind,
                        node: Box::new(self.parse_group_body(flags)?),
                    });
                }
                let spec = self.read_until('>')?;
                self.parse_named_or_balancing(&spec, flags)
            }
            '\'' => {
                let spec = self.read_until('\'')?;
                self.parse_named_or_balancing(&spec, flags)
            }
            '(' => self.parse_conditional(flags),
            'P' => {
                // Python spellings, accepted for consistency with the
                // regex/fancy-regex routing of non-balancing patterns.
                match self.bump() {
                    Some('<') => {
                        let name = self.read_until('>')?;
                        if !valid_name(&name) {
                            return Err(invalid(format!("invalid group name '{name}'")));
                        }
                        self.define_named(&name);
                        let node = self.parse_group_body(flags)?;
                        Ok(Node::Capture {
                            cap: Cap::Named(name),
                            node: Box::new(node),
                        })
                    }
                    Some('=') => {
                        let name = self.read_until(')')?;
                        if !valid_name(&name) {
                            return Err(invalid(format!("invalid group name '{name}'")));
                        }
                        self.refs.push(GroupRef::Named(name.clone()));
                        Ok(Node::Backref {
                            group: GroupRef::Named(name),
                            case_i: flags.i,
                        })
                    }
                    _ => Err(invalid("unrecognized grouping construct")),
                }
            }
            'i' | 'm' | 's' | 'x' | 'n' | '-' => {
                // Scoped options `(?flags:…)`; the bare directive
                // form is handled in parse_seq.
                let mut scoped = *flags;
                let mut negate = false;
                let mut ch = c;
                loop {
                    match ch {
                        'i' | 'm' | 's' | 'x' | 'n' => {
                            let value = !negate;
                            match ch {
                                'i' => scoped.i = value,
                                'm' => scoped.m = value,
                                's' => scoped.s = value,
                                'x' => scoped.x = value,
                                _ => scoped.n = value,
                            }
                        }
                        '-' if !negate => negate = true,
                        ':' => break,
                        _ => return Err(invalid("unrecognized grouping construct")),
                    }
                    ch = self
                        .bump()
                        .ok_or_else(|| invalid("unterminated group construct"))?;
                }
                self.parse_group_body(&scoped)
            }
            _ => Err(invalid("unrecognized grouping construct")),
        }
    }

    fn read_until(&mut self, end: char) -> Result<String, BalancingError> {
        let mut text = String::new();
        loop {
            match self.bump() {
                Some(c) if c == end => return Ok(text),
                Some(c) => text.push(c),
                None => return Err(invalid("unterminated group name")),
            }
        }
    }

    /// `(?<spec>…)` / `(?'spec'…)` where spec is `name`,
    /// `name1-name2` or `-name2`.
    fn parse_named_or_balancing(
        &mut self,
        spec: &str,
        flags: &Flags,
    ) -> Result<Node, BalancingError> {
        let parts: Vec<&str> = spec.split('-').collect();
        match parts.as_slice() {
            [name] => {
                if name.chars().all(|c| c.is_ascii_digit()) && !name.is_empty() {
                    let n: usize = name.parse().map_err(|_| invalid("invalid group number"))?;
                    self.define_numbered(n)?;
                    let node = self.parse_group_body(flags)?;
                    return Ok(Node::Capture {
                        cap: Cap::Numbered(n),
                        node: Box::new(node),
                    });
                }
                if !valid_name(name) {
                    return Err(invalid(format!("invalid group name '{name}'")));
                }
                self.define_named(name);
                let node = self.parse_group_body(flags)?;
                Ok(Node::Capture {
                    cap: Cap::Named(name.to_string()),
                    node: Box::new(node),
                })
            }
            [name1, name2] => {
                if name2.is_empty() {
                    return Err(invalid("balancing group with no group to pop"));
                }
                let push = if name1.is_empty() {
                    None
                } else if name1.chars().all(|c| c.is_ascii_digit()) {
                    let n: usize = name1.parse().map_err(|_| invalid("invalid group number"))?;
                    self.define_numbered(n)?;
                    Some(Cap::Numbered(n))
                } else if valid_name(name1) {
                    self.define_named(name1);
                    Some(Cap::Named(name1.to_string()))
                } else {
                    return Err(invalid(format!("invalid group name '{name1}'")));
                };
                let pop = if name2.chars().all(|c| c.is_ascii_digit()) {
                    let n: usize = name2.parse().map_err(|_| invalid("invalid group number"))?;
                    GroupRef::Number(n)
                } else if valid_name(name2) {
                    GroupRef::Named(name2.to_string())
                } else {
                    return Err(invalid(format!("invalid group name '{name2}'")));
                };
                self.refs.push(match &pop {
                    GroupRef::Number(n) => GroupRef::Number(*n),
                    GroupRef::Named(name) => GroupRef::Named(name.clone()),
                });
                let node = self.parse_group_body(flags)?;
                Ok(Node::Balancing {
                    push,
                    pop,
                    node: Box::new(node),
                })
            }
            _ => Err(invalid(format!("invalid group name '{spec}'"))),
        }
    }

    fn parse_conditional(&mut self, flags: &mut Flags) -> Result<Node, BalancingError> {
        // Cursor is just past '(?('.
        let cond = match self.peek() {
            Some('?') => {
                // Lookaround condition: the assertion group opens at
                // the '(' already consumed, so `?` starts it here.
                self.pos += 1;
                let kind = match self.bump() {
                    Some('=') => LookKind::AheadPos,
                    Some('!') => LookKind::AheadNeg,
                    Some('<') => match self.bump() {
                        Some('=') => LookKind::BehindPos,
                        Some('!') => LookKind::BehindNeg,
                        _ => return Err(invalid("invalid conditional")),
                    },
                    _ => return Err(invalid("invalid conditional")),
                };
                let inner = self.parse_group_body(flags)?;
                Cond::Look(kind, Box::new(inner))
            }
            Some('<') => {
                self.pos += 1;
                let name = self.read_until('>')?;
                self.expect(')')?;
                Cond::Group(self.group_ref(&name)?)
            }
            Some('\'') => {
                self.pos += 1;
                let name = self.read_until('\'')?;
                self.expect(')')?;
                Cond::Group(self.group_ref(&name)?)
            }
            Some(c) if c.is_ascii_digit() => {
                let mut text = String::new();
                while let Some(d) = self.peek() {
                    if d.is_ascii_digit() {
                        text.push(d);
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.expect(')')?;
                let n: usize = text.parse().map_err(|_| invalid("invalid group number"))?;
                self.refs.push(GroupRef::Number(n));
                Cond::Group(GroupRef::Number(n))
            }
            Some(c) if c.is_alphabetic() || c == '_' => {
                let mut name = String::new();
                while let Some(d) = self.peek() {
                    if d == ')' {
                        break;
                    }
                    name.push(d);
                    self.pos += 1;
                }
                self.expect(')')?;
                if !valid_name(&name) {
                    return Err(invalid(format!("invalid group name '{name}'")));
                }
                self.refs.push(GroupRef::Named(name.clone()));
                Cond::Group(GroupRef::Named(name))
            }
            // A general-expression condition is not a .NET construct
            // (only group references and lookarounds are), so this is
            // invalid in .NET too, not merely unsupported.
            _ => return Err(invalid("invalid conditional")),
        };
        let mut branch_flags = *flags;
        let yes = self.parse_seq(&mut branch_flags)?;
        // Exactly one top-level `|` separates the branches in .NET;
        // a second one (`(?(1)a|b|c)`) is invalid there, not a wider
        // no-branch, so the no-branch is a sequence and the `expect`
        // below rejects the extra separator.
        let no = if self.peek() == Some('|') {
            self.pos += 1;
            self.parse_seq(&mut branch_flags)?
        } else {
            Node::Empty
        };
        self.expect(')')?;
        Ok(Node::Conditional {
            cond,
            yes: Box::new(yes),
            no: Box::new(no),
        })
    }

    fn group_ref(&mut self, name: &str) -> Result<GroupRef, BalancingError> {
        let group = if !name.is_empty() && name.chars().all(|c| c.is_ascii_digit()) {
            let n: usize = name.parse().map_err(|_| invalid("invalid group number"))?;
            GroupRef::Number(n)
        } else if valid_name(name) {
            GroupRef::Named(name.to_string())
        } else {
            return Err(invalid(format!("invalid group name '{name}'")));
        };
        self.refs.push(match &group {
            GroupRef::Number(n) => GroupRef::Number(*n),
            GroupRef::Named(n) => GroupRef::Named(n.clone()),
        });
        Ok(group)
    }

    fn parse_escape(&mut self, flags: &Flags) -> Result<Node, BalancingError> {
        let c = self
            .bump()
            .ok_or_else(|| invalid("illegal \\ at end of pattern"))?;
        match c {
            '1'..='9' => self.parse_digit_escape(c, flags),
            'k' => {
                let name = match self.bump() {
                    Some('<') => self.read_until('>')?,
                    Some('\'') => self.read_until('\'')?,
                    _ => return Err(invalid("invalid named backreference")),
                };
                let group = self.group_ref(&name)?;
                Ok(Node::Backref {
                    group,
                    case_i: flags.i,
                })
            }
            'A' | 'G' => Ok(Node::Anchor(Anchor::StartText)),
            'z' => Ok(Node::Anchor(Anchor::EndText)),
            'Z' => Ok(Node::Anchor(Anchor::EndTextOrFinalNewline)),
            'b' => Ok(Node::WordBoundary(true)),
            'B' => Ok(Node::WordBoundary(false)),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => Ok(Node::Class(ClassNode {
                negated: c.is_ascii_uppercase(),
                case_i: flags.i,
                items: vec![ClassItem::Pred(class_escape_pred(c.to_ascii_lowercase()))],
                subtract: None,
            })),
            'p' | 'P' => {
                let pred = self.parse_unicode_property(c == 'P')?;
                Ok(Node::Class(ClassNode {
                    negated: false,
                    case_i: flags.i,
                    items: vec![ClassItem::Pred(pred)],
                    subtract: None,
                }))
            }
            '0' => {
                // Octal escape: \0 plus up to two more octal digits.
                let mut value = 0u32;
                for _ in 0..2 {
                    match self.peek() {
                        Some(d @ '0'..='7') => {
                            value = value * 8 + (d as u32 - '0' as u32);
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                let ch = char::from_u32(value).ok_or_else(|| invalid("invalid octal escape"))?;
                Ok(Node::Char(ch, flags.i))
            }
            _ => Ok(Node::Char(self.escape_char(c)?, flags.i)),
        }
    }

    /// A digit escape `\` + digits (cursor just past the first
    /// digit), resolved with .NET's octal-ambiguity rules
    /// (Microsoft Learn, "Backreference Constructs"): `\1`–`\9`
    /// are always backreferences; a multi-digit escape is a
    /// backreference when a group with that number is defined
    /// anywhere in the pattern (`(?<10001>a)\10001`), otherwise an
    /// octal character escape of up to three octal digits
    /// (`\16` with no group 16), and a multi-digit escape starting
    /// with `8`/`9` that names no group is a literal digit (`\80`
    /// matches `80`). Digits the escape does not consume are left
    /// for the caller to parse as literals, so a quantifier after
    /// the escape binds to the last of them, as in .NET. On the
    /// definition-collecting first pass the defined set is unknown,
    /// so every digit is consumed and a placeholder returned; the
    /// second pass re-parses with the real resolution.
    fn parse_digit_escape(&mut self, first: char, flags: &Flags) -> Result<Node, BalancingError> {
        let mut digits = String::new();
        digits.push(first);
        while let Some(d) = self.peek() {
            if d.is_ascii_digit() {
                digits.push(d);
                self.pos += 1;
            } else {
                break;
            }
        }
        let Some(defined) = &self.defined_numbers else {
            return Ok(Node::Empty);
        };
        // Single digit, or the whole number names a defined group:
        // a backreference (validated against the defined set by the
        // caller, so `\9` with no group 9 stays invalid).
        if digits.len() == 1 {
            let n = first as usize - '0' as usize;
            self.refs.push(GroupRef::Number(n));
            return Ok(Node::Backref {
                group: GroupRef::Number(n),
                case_i: flags.i,
            });
        }
        if let Ok(n) = digits.parse::<usize>() {
            if defined.contains(&n) {
                self.refs.push(GroupRef::Number(n));
                return Ok(Node::Backref {
                    group: GroupRef::Number(n),
                    case_i: flags.i,
                });
            }
        }
        if first == '8' || first == '9' {
            // Not octal, no such group: a literal digit; the rest
            // of the digits parse as ordinary literals.
            self.pos -= digits.len() - 1;
            return Ok(Node::Char(first, flags.i));
        }
        // Octal character escape: up to three octal digits.
        let mut value = 0u32;
        let mut consumed = 0usize;
        for d in digits.chars() {
            if consumed == 3 || !('0'..='7').contains(&d) {
                break;
            }
            value = value * 8 + (d as u32 - '0' as u32);
            consumed += 1;
        }
        self.pos -= digits.len() - consumed;
        let ch = char::from_u32(value).ok_or_else(|| invalid("invalid octal escape"))?;
        Ok(Node::Char(ch, flags.i))
    }

    /// The literal character an escape denotes (`\n`, `\x41`, `\.`, …).
    /// Unknown alphanumeric escapes are invalid in .NET too.
    fn escape_char(&mut self, c: char) -> Result<char, BalancingError> {
        match c {
            'a' => Ok('\u{7}'),
            'e' => Ok('\u{1B}'),
            'f' => Ok('\u{C}'),
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'v' => Ok('\u{B}'),
            'x' => {
                let mut value = 0u32;
                for _ in 0..2 {
                    let d = self
                        .bump()
                        .and_then(|d| d.to_digit(16))
                        .ok_or_else(|| invalid("invalid \\x escape"))?;
                    value = value * 16 + d;
                }
                char::from_u32(value).ok_or_else(|| invalid("invalid \\x escape"))
            }
            'u' => {
                let mut value = 0u32;
                for _ in 0..4 {
                    let d = self
                        .bump()
                        .and_then(|d| d.to_digit(16))
                        .ok_or_else(|| invalid("invalid \\u escape"))?;
                    value = value * 16 + d;
                }
                char::from_u32(value).ok_or_else(|| invalid("invalid \\u escape"))
            }
            'c' => {
                let d = self.bump().ok_or_else(|| invalid("invalid \\c escape"))?;
                if d.is_ascii_alphabetic() {
                    Ok((d.to_ascii_uppercase() as u8 & 0x1F) as char)
                } else {
                    Err(invalid("invalid \\c escape"))
                }
            }
            c if c.is_alphanumeric() => Err(invalid(format!("unrecognized escape \\{c}"))),
            c => Ok(c),
        }
    }

    /// `\p{Name}` / `\P{Name}` (cursor just past the `p`/`P`), also
    /// the single-letter `\pL` form the other engines accept.
    fn parse_unicode_property(&mut self, negated: bool) -> Result<Pred, BalancingError> {
        let name = if self.peek() == Some('{') {
            self.pos += 1;
            self.read_until('}')?
        } else {
            let c = self.bump().ok_or_else(|| invalid("invalid \\p escape"))?;
            c.to_string()
        };
        unicode_property_pred(&name, negated)
    }

    /// The literal character a class escape denotes (cursor just
    /// past the escaped character). Digit escapes are never
    /// backreferences inside a class in .NET: `\0`-`\7` start an
    /// octal character escape of up to three octal digits
    /// (`[\16]` is U+000E; digits past the third, or an `8`/`9`,
    /// stay literal class members) and `\8` / `\9` are the
    /// literal digits. `\b` is backspace here, not a boundary.
    fn class_escape_char(&mut self, e: char) -> Result<char, BalancingError> {
        match e {
            'b' => Ok('\u{8}'),
            '8' | '9' => Ok(e),
            '0'..='7' => {
                let mut value = e as u32 - '0' as u32;
                for _ in 0..2 {
                    match self.peek() {
                        Some(d @ '0'..='7') => {
                            value = value * 8 + (d as u32 - '0' as u32);
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                char::from_u32(value).ok_or_else(|| invalid("invalid octal escape"))
            }
            _ => self.escape_char(e),
        }
    }

    fn parse_class(&mut self, flags: &Flags) -> Result<Node, BalancingError> {
        Ok(Node::Class(self.parse_class_node(flags)?))
    }

    /// A character class body, cursor just past `[`, through the
    /// closing `]`. .NET class subtraction (`[base-[excluded]]`)
    /// recurses for the excluded group, which may itself be negated
    /// or a nested subtraction; the subtraction must be the last
    /// element, so anything but the outer `]` after the excluded
    /// group is invalid, as in .NET.
    fn parse_class_node(&mut self, flags: &Flags) -> Result<ClassNode, BalancingError> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err(invalid("character class nesting too deep"));
        }
        let result = self.parse_class_node_inner(flags);
        self.depth -= 1;
        result
    }

    fn parse_class_node_inner(&mut self, flags: &Flags) -> Result<ClassNode, BalancingError> {
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut items: Vec<ClassItem> = Vec::new();
        let mut first = true;
        loop {
            let c = self
                .peek()
                .ok_or_else(|| invalid("unterminated character class"))?;
            if c == ']' && !first {
                self.pos += 1;
                break;
            }
            first = false;
            // `-[` after a non-empty base group is .NET class
            // subtraction (`[a-z-[b]]`), not a literal '-' and a
            // nested class. A leading '-' stays a literal.
            if c == '-' && self.peek_at(1) == Some('[') && !items.is_empty() {
                self.pos += 2; // "-["
                let excluded = self.parse_class_node(flags)?;
                self.expect(']')?;
                return Ok(ClassNode {
                    negated,
                    case_i: flags.i,
                    items,
                    subtract: Some(Box::new(excluded)),
                });
            }
            // One class element: a predicate escape, or a single char
            // that may start a range.
            let lo = if c == '\\' {
                self.pos += 1;
                let e = self
                    .bump()
                    .ok_or_else(|| invalid("unterminated character class"))?;
                match e {
                    'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                        items.push(ClassItem::Pred({
                            let pred = class_escape_pred(e.to_ascii_lowercase());
                            if e.is_ascii_uppercase() {
                                Box::new(move |ch| !pred(ch)) as Pred
                            } else {
                                pred
                            }
                        }));
                        continue;
                    }
                    'p' | 'P' => {
                        items.push(ClassItem::Pred(self.parse_unicode_property(e == 'P')?));
                        continue;
                    }
                    _ => self.class_escape_char(e)?,
                }
            } else {
                self.pos += 1;
                c
            };
            // Range? `-` followed by something other than the closing
            // `]`. `-[` is .NET class subtraction, not a range.
            if self.peek() == Some('-') && self.peek_at(1).map_or(false, |n| n != ']') {
                if self.peek_at(1) == Some('[') {
                    // `[ab-[c]]`: the char just read ends the base
                    // group; `-[` starts the subtraction.
                    items.push(ClassItem::Char(lo));
                    self.pos += 2; // "-["
                    let excluded = self.parse_class_node(flags)?;
                    self.expect(']')?;
                    return Ok(ClassNode {
                        negated,
                        case_i: flags.i,
                        items,
                        subtract: Some(Box::new(excluded)),
                    });
                }
                self.pos += 1; // '-'
                let hi = if self.peek() == Some('\\') {
                    self.pos += 1;
                    let e = self
                        .bump()
                        .ok_or_else(|| invalid("unterminated character class"))?;
                    match e {
                        'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'p' | 'P' => {
                            return Err(invalid("invalid character class range"));
                        }
                        _ => self.class_escape_char(e)?,
                    }
                } else {
                    self.bump()
                        .ok_or_else(|| invalid("unterminated character class"))?
                };
                if hi < lo {
                    return Err(invalid("character class range in reverse order"));
                }
                items.push(ClassItem::Range(lo, hi));
            } else {
                items.push(ClassItem::Char(lo));
            }
        }
        Ok(ClassNode {
            negated,
            case_i: flags.i,
            items,
            subtract: None,
        })
    }
}

/// `\d` / `\w` / `\s` predicates, delegated to the `regex` crate so
/// the Unicode definitions match the non-balancing routing.
fn class_escape_pred(kind: char) -> Pred {
    let pattern = match kind {
        'd' => r"^\d$",
        'w' => r"^\w$",
        _ => r"^\s$",
    };
    let re = regex::Regex::new(pattern).expect("static class escape pattern");
    Box::new(move |c: char| {
        let mut buf = [0u8; 4];
        re.is_match(c.encode_utf8(&mut buf))
    })
}

/// `\p{Name}` predicate: .NET `Is…` block names expand from the
/// Unicode block table; categories/scripts delegate to the `regex`
/// crate. An unknown name is invalid in .NET too.
fn unicode_property_pred(name: &str, negated: bool) -> Result<Pred, BalancingError> {
    // `get(..2)`, not `name[..2]`: a crafted `\p{€}` / `\p{😀x}` name
    // starts with a multibyte char, and slicing at byte 2 panicked
    // instead of reporting the unknown property as invalid.
    if name.len() > 2 && name.get(..2).is_some_and(|h| h.eq_ignore_ascii_case("is")) {
        if let Some(ranges) = block_ranges(&normalise_block_name(&name[2..])) {
            let ranges: Vec<(u32, u32)> = ranges.to_vec();
            return Ok(Box::new(move |c: char| {
                let cp = c as u32;
                let hit = ranges
                    .binary_search_by(|&(lo, hi)| {
                        if cp < lo {
                            std::cmp::Ordering::Greater
                        } else if cp > hi {
                            std::cmp::Ordering::Less
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .is_ok();
                hit != negated
            }));
        }
        return Err(invalid(format!("unknown property '{name}'")));
    }
    let p = if negated { 'P' } else { 'p' };
    let pattern = format!("^\\{p}{{{name}}}$");
    match regex::Regex::new(&pattern) {
        Ok(re) => Ok(Box::new(move |c: char| {
            let mut buf = [0u8; 4];
            re.is_match(c.encode_utf8(&mut buf))
        })),
        Err(_) => Err(invalid(format!("unknown property '{name}'"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, text: &str) -> bool {
        match BalancingRegex::compile(pattern, true) {
            Ok(re) => re.is_match(text),
            Err(BalancingError::Unsupported(what)) => {
                panic!("{pattern:?} unexpectedly unsupported: {what}")
            }
            Err(BalancingError::Invalid(e)) => panic!("{pattern:?} unexpectedly invalid: {e}"),
        }
    }

    #[test]
    fn nested_brackets_balance() {
        // The canonical .NET balanced-parentheses pattern.
        let pat = r"^\((?>[^()]+|\((?<depth>)|\)(?<-depth>))*(?(depth)(?!))\)$";
        assert!(matches(pat, "()"));
        assert!(matches(pat, "(a(b)c)"));
        assert!(matches(pat, "((1-3)*(3-1))"));
        assert!(!matches(pat, "(a(b)c"));
        assert!(!matches(pat, "(a)b)"));
        assert!(!matches(pat, ")a("));
        // The Microsoft Learn angle-bracket form, quote spelling.
        let pat2 = r"^[^<>]*(((?'Open'<)[^<>]*)+((?'Close-Open'>)[^<>]*)+)*(?(Open)(?!))$";
        assert!(matches(pat2, "<a<b>c>"));
        assert!(matches(pat2, "plain"));
        assert!(!matches(pat2, "<a<b>"));
        assert!(!matches(pat2, "a>b<"));
    }

    #[test]
    fn push_pop_and_empty_stack_failure() {
        // Equal numbers of o and c, in order (RegexBuddy's example).
        let pat = r"^(?<open>o)+(?<close-open>c)+$";
        assert!(matches(pat, "oc"));
        assert!(matches(pat, "oooccc"));
        // Without a trailing conditional the pattern only bounds
        // c <= o: a surplus of opens still matches, as in .NET.
        assert!(matches(pat, "ooc"));
        assert!(!matches(pat, "occc"));
        assert!(!matches(pat, "co"));
        // A pop on an empty stack fails the alternative and
        // backtracks: the loop stops instead of eating the outer ')'.
        let pat2 = r"^\((?:[^()]|\((?<d>)|\)(?<-d>))*\)$";
        assert!(matches(pat2, "(a(b)c)"));
        assert!(!matches(pat2, "(a)b)"));
        // Pure counter: empty push/pop groups.
        let pat3 = r"^(?:a(?<d>)|b(?<-d>))*(?(d)(?!))$";
        assert!(matches(pat3, "aabb"));
        assert!(matches(pat3, ""));
        assert!(!matches(pat3, "aab"));
        assert!(!matches(pat3, "abb"));
        assert!(!matches(pat3, "ba"));
    }

    #[test]
    fn balancing_capture_is_the_interval() {
        // name1 captures from the end of the popped capture to the
        // start of the balancing group: after oooccc the last close
        // capture is "oocc" (RegexBuddy's worked example), so a
        // backreference to it must match that text.
        let pat = r"^(?<open>o)+(?<close-open>c)+\k<close>$";
        assert!(matches(pat, "ooocccoocc"));
        assert!(!matches(pat, "ooocccocc"));
        // Inner-content capture: (?<inner-open>) grabs what was
        // between the pair.
        let pat2 = r"^\((?<open>)[^()]*(?<inner-open>)\)\k<inner>$";
        assert!(matches(pat2, "(abc)abc"));
        assert!(!matches(pat2, "(abc)abd"));
    }

    #[test]
    fn conditionals_and_named_groups_interact() {
        // Group conditional on the stack, both spellings.
        assert!(matches(r"^(?<d>a)?(?(d)b|c)$", "ab"));
        assert!(matches(r"^(?<d>a)?(?(<d>)b|c)$", "c"));
        assert!(!matches(r"^(?<d>a)?(?(d)b|c)$", "a"));
        // Lookaround conditional whose assertion captures: the
        // capture persists into the yes-branch (the fancy-regex
        // rewrite cannot express this form at all).
        let pat = r"^(?(?=(?<w>a))a\k<w>|b)$";
        assert!(matches(pat, "aa"));
        assert!(matches(pat, "b"));
        assert!(!matches(pat, "ab"));
        // Numbered groups are numbered before named ones (.NET):
        // group 1 is (x) even though (?<d>…) opens first.
        assert!(matches(r"^(?<d>a)(x)\1$", "axx"));
        assert!(!matches(r"^(?<d>a)(x)\1$", "axa"));
        // Backreference to a popped-then-revealed capture.
        assert!(matches(r"^(?<d>a)(?<d>b)(?<-d>)\k<d>$", "aba"));
        assert!(!matches(r"^(?<d>a)(?<d>b)(?<-d>)\k<d>$", "abb"));
    }

    #[test]
    fn undefined_groups_are_invalid_not_unsupported() {
        for pat in [
            r"(?<a-b>x)",       // pop of never-defined b
            r"(?<-d>x)",        // pop of never-defined d
            r"(?<d>x)\k<nope>", // backreference to undefined name
            r"(?<d>x)(?(nope)a|b)",
            r"(?<d>x)\2", // only one group defined
            r"(?<d>x",    // unterminated
            r"(?<d>x)**", // nested quantifier
        ] {
            assert!(
                matches!(
                    BalancingRegex::compile(pat, true),
                    Err(BalancingError::Invalid(_))
                ),
                "{pat:?} should be invalid"
            );
        }
        // An explicitly numbered group past the old 10,000 sanity
        // bound is valid .NET and now evaluates (sparse slots), so
        // it is neither invalid nor unsupported.
        assert!(matches(r"^(?<d>x)(?<-d>)(?<10001>y)$", "xy"));
    }

    #[test]
    fn class_subtraction_evaluates() {
        // Plain subtraction, case-insensitively (the helper compiles
        // with IgnoreCase, like the call sites): vowels excluded.
        let pat = r"^(?<d>x)(?<-d>)[a-z-[aeiou]]$";
        assert!(matches(pat, "xb"));
        assert!(matches(pat, "xB"));
        assert!(!matches(pat, "xa"));
        assert!(!matches(pat, "xA"));
        assert!(!matches(pat, "x1"));
        // Subtraction after a single char and after a predicate.
        assert!(matches(r"^(?<d>x)(?<-d>)[ab-[b]]$", "xa"));
        assert!(!matches(r"^(?<d>x)(?<-d>)[ab-[b]]$", "xb"));
        assert!(matches(r"^(?<d>x)(?<-d>)[\w-[\d]]$", "xa"));
        assert!(!matches(r"^(?<d>x)(?<-d>)[\w-[\d]]$", "x5"));
        // Nested subtraction evaluates innermost-out (Microsoft
        // Learn's example): [a-z-[d-w-[m-o]]] = a-c, m-o, x-z.
        let nested = r"^(?<d>x)(?<-d>)[a-z-[d-w-[m-o]]]$";
        for text in ["xb", "xm", "xo", "xy"] {
            assert!(matches(nested, text), "{text:?} should match");
        }
        for text in ["xd", "xl", "xp", "xw"] {
            assert!(!matches(nested, text), "{text:?} should not match");
        }
        // Negated base group: [^0-9-[a]] is "not a digit, not a".
        let neg_base = r"^(?<d>x)(?<-d>)[^0-9-[a]]$";
        assert!(matches(neg_base, "xb"));
        assert!(!matches(neg_base, "xa"));
        assert!(!matches(neg_base, "x5"));
        // Negated excluded group: [a-z-[^b]] leaves only b.
        let neg_excluded = r"^(?<d>x)(?<-d>)[a-z-[^b]]$";
        assert!(matches(neg_excluded, "xb"));
        assert!(!matches(neg_excluded, "xc"));
        assert!(!matches(neg_excluded, "x1"));
        // Subtraction must be the last element and must close:
        // both are invalid in .NET too, not merely unsupported.
        for pat in [
            r"(?<d>x)(?<-d>)[0-9-[4-6]a-f]",
            r"(?<d>x)(?<-d>)[a-z-[b]-[c]]",
            r"(?<d>x)(?<-d>)[a-z-[b]",
        ] {
            assert!(
                matches!(
                    BalancingRegex::compile(pat, true),
                    Err(BalancingError::Invalid(_))
                ),
                "{pat:?} should be invalid"
            );
        }
    }

    #[test]
    fn explicitly_numbered_groups_evaluate() {
        // Explicit numbers, both spellings: group 2 opens first.
        assert!(matches(r"^(?<2>a)(?<1>b)\1\2$", "abba"));
        assert!(!matches(r"^(?<2>a)(?<1>b)\1\2$", "abab"));
        assert!(matches(r"^(?'2'a)(?'1'b)\1\2$", "abba"));
        // Unnamed groups are numbered first, skipping the explicit
        // definition: (b) is group 1, (?<2>a) is group 2.
        assert!(matches(r"^(?<2>a)(b)\1\2$", "abba"));
        assert!(!matches(r"^(?<2>a)(b)\1\2$", "abab"));
        // Named groups take the first numbers after the unnamed and
        // explicitly numbered ones: x is group 2 here.
        assert!(matches(r"^(?<1>a)(?<x>b)\2$", "abb"));
        assert!(matches(r"^(?<1>a)(?<x>b)\1$", "aba"));
        // A balancing push can target an explicit number: the
        // interval capture lands in group 2.
        assert!(matches(r"^(?<d>o)+(?<2-d>c)+\2$", "ooocccoocc"));
        assert!(!matches(r"^(?<d>o)+(?<2-d>c)+\2$", "ooocccocc"));
        // A balancing pop can name an explicit number.
        assert!(matches(r"^(?<1>o)(?<-1>c)$", "oc"));
        assert!(!matches(r"^(?<1>o)(?<-1>c)$", "o"));
        // Sparse explicit numbers define no other groups, and
        // group 0 cannot be redefined: both invalid, as in .NET.
        for pat in [
            r"(?<3>a)\1",
            r"(?<0>a)",
            r"(?<d>x)(?<-d>)(?<2>y)\1",
            // Past .NET's Int32 group numbers: not assignable.
            r"(?<2147483648>a)",
        ] {
            assert!(
                matches!(
                    BalancingRegex::compile(pat, true),
                    Err(BalancingError::Invalid(_))
                ),
                "{pat:?} should be invalid"
            );
        }
    }

    #[test]
    fn explicitly_numbered_groups_past_10000_evaluate() {
        // .NET places no 10,000 bound on a numeric group name
        // (Microsoft Learn, "Named numeric backreferences": the
        // group is explicitly named "10001"); every reference form
        // reaches it. Capture stacks are dense slots, so even the
        // largest Int32 group number costs one slot.
        assert!(matches(r"^(?<10001>a)\k<10001>$", "aa"));
        assert!(!matches(r"^(?<10001>a)\k<10001>$", "ab"));
        assert!(matches(r"^(?'10001'a)\k'10001'$", "aa"));
        // Bare multi-digit backreference: \10001 names the defined
        // group, it is not \1 followed by literal digits (group 1
        // is not even defined here).
        assert!(matches(r"^(?<10001>a)\10001$", "aa"));
        assert!(!matches(r"^(?<10001>a)\10001$", "a10001"));
        assert!(matches(r"^(?<2147483647>a)\k<2147483647>$", "aa"));
        // Conditional and balancing push/pop on a huge number.
        assert!(matches(r"^(?<10001>a)?(?(10001)b|c)$", "ab"));
        assert!(matches(r"^(?<10001>a)?(?(10001)b|c)$", "c"));
        assert!(matches(r"^(?<d>o)+(?<10001-d>c)+\k<10001>$", "ooocccoocc"));
        assert!(matches(r"^(?<10001>o)(?<-10001>c)$", "oc"));
        // A named group alongside a huge explicit number still
        // resolves by name.
        assert!(matches(r"^(?<10001>a)(?<x>b)\k<x>\k<10001>$", "abba"));
        // Sparse stays sparse at any magnitude.
        assert!(matches!(
            BalancingRegex::compile(r"(?<10001>a)\1", true),
            Err(BalancingError::Invalid(_))
        ));
    }

    #[test]
    fn digit_escapes_follow_dotnet_octal_ambiguity() {
        // \10+ with no such group is an octal character escape
        // (Microsoft Learn, "Backreference Constructs"), not \1
        // plus a literal digit: \16 is U+000E here.
        assert!(matches("^a\\16$", "a\u{e}"));
        assert!(!matches("^a\\16$", "a6"));
        // Only up to three octal digits are consumed; a following
        // digit is a literal (and takes any quantifier).
        assert!(matches("^\\1011$", "A1"));
        assert!(matches("^\\169$", "\u{e}9"));
        // A multi-digit escape starting with 8/9 that names no
        // group is a literal digit; the rest are literals too.
        assert!(matches(r"^\80$", "80"));
        assert!(matches(r"^\91$", "91"));
        // …but when the number is a defined group it is a
        // backreference, 8/9 start included.
        assert!(matches(r"^(?<80>a)\80$", "aa"));
        assert!(!matches(r"^(?<80>a)\80$", "a80"));
        assert!(matches(r"^(?<16>a)\16$", "aa"));
        // \1-\9 are always backreferences: undefined stays
        // invalid, never an octal escape.
        assert!(matches!(
            BalancingRegex::compile(r"\9", true),
            Err(BalancingError::Invalid(_))
        ));
    }

    #[test]
    fn class_digit_escapes_are_octal_or_literal_never_backrefs() {
        // In a class `\0`-`\7` start an octal escape of up to
        // three octal digits and `\8` / `\9` are literal digits,
        // at either end of a range and in a subtraction's excluded
        // set too (the translator rewrites these for the other
        // engines; evaluator-routed patterns parse them here).
        assert!(matches(r"^[\16]$", "\u{e}"));
        assert!(matches(r"^[\1]$", "\u{1}"));
        assert!(matches(r"^[\0]$", "\u{0}"));
        assert!(matches(r"^[\8]$", "8"));
        assert!(!matches(r"^[\8]$", "\u{8}"));
        assert!(matches(r"^[\9]$", "9"));
        assert!(matches(r"^[\1011]$", "A"));
        assert!(matches(r"^[\1011]$", "1"));
        assert!(matches(r"^[\18]$", "8"));
        assert!(matches(r"^[\0-\7]$", "\u{3}"));
        assert!(!matches(r"^[\0-\7]$", "a"));
        assert!(matches(r"^[\101-\132]$", "M"));
        assert!(matches(r"^[\8-\9]$", "9"));
        assert!(matches(r"^[a-z-[\8]]$", "b"));
        assert!(!matches(r"^[a-z-[\8]]$", "8"));
        assert!(matches!(
            BalancingRegex::compile(r"^[\20-\16]$", true),
            Err(BalancingError::Invalid(_))
        ));
    }

    #[test]
    fn general_constructs_around_balancing() {
        // Case-insensitivity, classes, lazy quantifiers, atomic
        // groups, lookbehind, inline flags, comments, \p blocks.
        assert!(matches(r"^(?<d>A)(?<-d>b)$", "Ab"));
        assert!(matches(r"^(?<d>[0-9]+?)(?<-d>x)$", "123x"));
        assert!(matches(r"^(?i)(?<d>a)(?<-d>B)$", "Ab"));
        assert!(matches(r"^(?<d>a)(?#note)(?<-d>b)$", "ab"));
        assert!(matches(r"^(?<d>\p{IsGreekandCoptic})(?<-d>)$", "α"));
        assert!(!matches(r"^(?<d>\p{IsGreekandCoptic})(?<-d>)$", "a"));
        assert!(matches(r"(?<d>a)(?<-d>)(?<=a)b", "ab"));
        assert!(matches(r"^(?>a|ab)(?<d>c)(?<-d>)$", "ac"));
        assert!(!matches(r"^(?>ab|a)b(?<d>c)(?<-d>)$", "abc"));
        // Unanchored search finds the balanced substring.
        assert!(matches(r"\((?<d>)a\)(?<-d>)", "xx(a)yy"));
    }

    #[test]
    fn multibyte_property_name_is_invalid_not_panic() {
        // `\p{€}` routed here by a balancing group / class subtraction
        // used to panic slicing the name at byte 2 (inside '€'); an
        // unknown property is invalid in .NET too, so it must surface
        // as `Invalid`, exactly like the non-balancing routing.
        for pat in [r"(?<d>x)(?<-d>y)\p{€}", r"[a-[b]]\p{😀x}", r"\p{€€}"] {
            assert!(
                matches!(
                    BalancingRegex::compile(pat, true),
                    Err(BalancingError::Invalid(_))
                ),
                "{pat:?} must be Invalid, not a panic"
            );
        }
    }
}
