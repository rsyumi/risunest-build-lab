//! Classical backtracking execution engine

use crate::api::Match;
use crate::bytesearch;
use crate::cursor;
use crate::cursor::{Backward, Direction, Forward};
use crate::exec;
use crate::indexing::{AsciiInput, ElementType, InputIndexer, Utf8Input};
#[cfg(not(feature = "utf16"))]
use crate::insn::StartPredicate;
use crate::first::{ANY, bit};
use crate::insn::{CompiledRegex, Insn, LoopFields};
use crate::control::{ExecutionPolicy, Unbounded};
use crate::matchers::CharProperties;
use crate::memo::{Forgets, Known, LOOK, LOOK_ON, Memo, Memory};
use crate::position::PositionType;
use crate::scm;
use crate::scm::SingleCharMatcher;
use crate::types::{CaptureGroupID, GroupData, IP, LoopData, LoopID, MAX_CAPTURE_GROUPS};
use crate::util::DebugCheckIndex;
#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use core::ops::Range;

#[derive(Clone, Debug)]
enum BacktrackInsn<Input: InputIndexer> {
    /// Nothing more to backtrack.
    /// This "backstops" our stack.
    Exhausted,

    /// Restore the IP and position.
    SetPosition { ip: IP, pos: Input::Position },

    SetLoopData {
        id: LoopID,
        data: LoopData<Input::Position>,
    },

    SetCaptureGroup {
        id: CaptureGroupID,
        data: GroupData<Input::Position>,
    },

    EnterNonGreedyLoop {
        // The IP of the loop.
        // This is guaranteed to point to an EnterLoopInsn.
        ip: IP,
        // The input position of the loop before entering it.
        // This is used to set up backtracking that restores this position.
        orig_pos: Input::Position,
        data: LoopData<Input::Position>,
    },

    GreedyLoop1Char {
        continuation: IP,
        min: Input::Position,
        max: Input::Position,
    },

    NonGreedyLoop1Char {
        continuation: IP,
        // Where the loop ended last.
        pos: Input::Position,
        // How many characters it may still take.
        left: usize,
    },

    /// Nothing is restored. The attempt at this point of the memory has failed.
    /// It began after `since` steps.
    Memo { at: u32, row: u16, since: u32, pos: Input::Position },
    /// `GreedyLoop1Char` without an upper bound, which notes each place as failed and passes over the known ones.
    /// `rows` are those of `min` and of the places behind it.
    /// The loop began after `since` steps.
    MemoGreedy { at: u32, rows: (u16, u16), since: u32, min: Input::Position, max: Input::Position },
    /// As `MemoGreedy` for `NonGreedyLoop1Char`. All from `from` to `pos` is noted at once at the end.
    MemoLazy { at: u32, rows: (u16, u16), since: u32, from: Input::Position, pos: Input::Position },
}

enum Backtrack {
    Resume,
    /// Nothing more to backtrack.
    Exhausted,
    /// The memory knows that the body of the lookaround matches.
    Succeeds,
}

/// What comes of a loop over one character with a memory.
enum Scan { Goes(IP), Fails, Succeeds }

#[derive(Debug, Default)]
struct State<Position: PositionType> {
    loops: Vec<LoopData<Position>>,
    groups: Vec<GroupData<Position>>,
}

#[derive(Debug)]
pub(crate) struct MatchAttempter<'a, Input: InputIndexer, Policy = Unbounded, Mem = Forgets> {
    memory: Mem,
    policy: Policy,
    re: &'a CompiledRegex,
    bts: Vec<BacktrackInsn<Input>>,
    s: State<Input::Position>,
}

impl<'a, Input: InputIndexer> MatchAttempter<'a, Input> {
    pub(crate) fn new(re: &'a CompiledRegex, entry: Input::Position) -> Self {
        Self {
            memory: Forgets,
            policy: Unbounded,
            re,
            bts: vec![BacktrackInsn::Exhausted],
            s: State {
                loops: vec![LoopData::new(entry); re.loops as usize],
                groups: vec![GroupData::new(); re.groups as usize],
            },
        }
    }

}

impl<'a, Input: InputIndexer, Policy: ExecutionPolicy<Input>, Mem: Memory> MatchAttempter<'a, Input, Policy, Mem> {
    #[cfg(all(feature = "std", feature = "utf16"))]
    fn try_new(re: &'a CompiledRegex, entry: Input::Position, mut policy: Policy, memory: Mem) -> Result<Self, Policy::Error> {
        let mut bts = Vec::new();
        Self::push_to(&mut policy, &mut bts, BacktrackInsn::Exhausted)?;
        let mut loops = Vec::new();
        policy.reserve(&mut loops, re.loops as usize)?;
        for _ in 0..re.loops { policy.charge(1)?; loops.push(LoopData::new(entry)); }
        let mut groups = Vec::new();
        policy.reserve(&mut groups, re.groups as usize)?;
        for _ in 0..re.groups { policy.charge(1)?; groups.push(GroupData::new()); }
        Ok(Self { re, bts, s: State { loops, groups }, policy, memory })
    }

    #[inline(always)]
    fn push_to(policy: &mut Policy, bts: &mut Vec<BacktrackInsn<Input>>, bt: BacktrackInsn<Input>) -> Result<(), Policy::Error> {
        policy.charge(1)?;
        policy.reserve(bts, 1)?;
        bts.push(bt);
        Ok(())
    }

    #[inline(always)]
    fn push_backtrack(&mut self, bt: BacktrackInsn<Input>) -> Result<(), Policy::Error> {
        Self::push_to(&mut self.policy, &mut self.bts, bt)
    }

    #[inline(always)]
    fn pop_backtrack(&mut self) {
        // Note we never pop the last instruction so this will never be empty.
        debug_assert!(!self.bts.is_empty());
        if cfg!(feature = "prohibit-unsafe") {
            self.bts.pop();
        } else {
            unsafe { self.bts.set_len(self.bts.len() - 1) }
        }
    }

    /// Remembers a capture group before it changes. An entry on top that restores the same group is undone together
    /// with this one and has the last word, so it is enough on its own.
    #[inline(always)]
    fn save_group(
        policy: &mut Policy,
        bts: &mut Vec<BacktrackInsn<Input>>,
        group: CaptureGroupID,
        data: GroupData<Input::Position>,
    ) -> Result<(), Policy::Error> {
        if matches!(bts.last(), Some(BacktrackInsn::SetCaptureGroup { id, .. }) if *id == group) {
            return Ok(());
        }
        Self::push_to(policy, bts, BacktrackInsn::SetCaptureGroup { id: group, data })
    }

    /// As `save_group`, for the state of a loop.
    fn save_loop(
        policy: &mut Policy,
        bts: &mut Vec<BacktrackInsn<Input>>,
        loop_fields: &LoopFields,
        data: LoopData<Input::Position>,
    ) -> Result<(), Policy::Error> {
        if matches!(bts.last(), Some(BacktrackInsn::SetLoopData { id, .. }) if *id == loop_fields.loop_id) {
            return Ok(());
        }
        Self::push_to(policy, bts, BacktrackInsn::SetLoopData { id: loop_fields.loop_id, data })
    }

    fn prepare_to_enter_loop(
        policy: &mut Policy,
        bts: &mut Vec<BacktrackInsn<Input>>,
        pos: Input::Position,
        loop_fields: &LoopFields,
        loop_data: &mut LoopData<Input::Position>,
    ) -> Result<(), Policy::Error> {
        Self::save_loop(policy, bts, loop_fields, *loop_data)?;
        loop_data.iters += 1;
        loop_data.entry = pos;
        Ok(())
    }

    fn run_loop(
        &mut self,
        loop_fields: &'a LoopFields,
        pos: Input::Position,
        ip: IP,
    ) -> Result<Option<IP>, Policy::Error> {
        let loop_data = &mut self.s.loops[loop_fields.loop_id as usize];
        let iteration = loop_data.iters;

        let do_taken = iteration < loop_fields.max_iters;
        let do_not_taken = iteration >= loop_fields.min_iters;

        let loop_taken_ip = ip + 1;
        let loop_not_taken_ip = loop_fields.exit as IP;

        // If we have looped more than the minimum number of iterations, reject empty
        // matches. ES6 21.2.2.5.1 Note 4: "once the minimum number of
        // repetitions has been satisfied, any more expansions of Atom that match the
        // empty character sequence are not considered for further repetitions."
        if loop_data.entry == pos && iteration > loop_fields.min_iters {
            return Ok(None);
        }

        Ok(match (do_taken, do_not_taken) {
            (false, false) => {
                // No arms viable.
                None
            }
            (false, true) => {
                // Only skipping is viable.
                Some(loop_not_taken_ip)
            }
            (true, false) => {
                // Only entering is viable.
                Self::prepare_to_enter_loop(&mut self.policy, &mut self.bts, pos, loop_fields, loop_data)?;
                Some(loop_taken_ip)
            }
            (true, true) if !loop_fields.greedy => {
                // Both arms are viable; backtrack into the loop.
                let orig_pos = loop_data.entry;
                loop_data.entry = pos;
                Self::push_to(&mut self.policy, &mut self.bts, BacktrackInsn::EnterNonGreedyLoop {
                    ip,
                    orig_pos,
                    data: *loop_data,
                })?;
                Some(loop_not_taken_ip)
            }
            (true, true) => {
                debug_assert!(loop_fields.greedy, "Should be greedy");
                // Both arms are viable; backtrack out of the loop.
                Self::push_to(&mut self.policy, &mut self.bts, BacktrackInsn::SetPosition {
                    ip: loop_not_taken_ip,
                    pos,
                })?;
                Self::prepare_to_enter_loop(&mut self.policy, &mut self.bts, pos, loop_fields, loop_data)?;
                Some(loop_taken_ip)
            }
        })
    }

    // Drive the loop up to \p max times.
    // \return the position (min, max), or None on failure.
    #[inline(always)]
    fn run_scm_loop_impl<Dir: Direction, Scm: SingleCharMatcher<Input, Dir>>(
        policy: &mut Policy,
        input: &Input,
        mut pos: Input::Position,
        min: usize,
        max: usize,
        dir: Dir,
        matcher: Scm,
    ) -> Result<Option<(Input::Position, Input::Position)>, Policy::Error> {
        debug_assert!(min <= max, "min should be <= max");
        // Drive the iteration min times.
        // That tells us the min position.
        for _ in 0..min {
            policy.charge(1)?;
            if !matcher.matches(input, dir, &mut pos) {
                return Ok(None);
            }
        }
        let min_pos = pos;

        // Drive it up to the max.
        for _ in 0..(max - min) {
            policy.charge(1)?;
            let saved = pos;
            if !matcher.matches(input, dir, &mut pos) {
                pos = saved;
                break;
            }
        }
        let max_pos = pos;
        Ok(Some((min_pos, max_pos)))
    }

    // Helper function to extract the duplicated match blocks that handle different instruction types
    // with different matcher functions. This significantly reduces code duplication and compile times.
    fn with_scm_loop_impl<Dir: Direction>(
        policy: &mut Policy,
        re: &CompiledRegex,
        input: &Input,
        pos: Input::Position,
        min: usize,
        max: usize,
        dir: Dir,
        body: IP,
    ) -> Result<Option<(Input::Position, Input::Position)>, Policy::Error> {
        match re.insns.iat(body) {
            &Insn::Char(c) => {
                let Some(c) = <<Input as InputIndexer>::Element as ElementType>::try_from(c) else { return Ok(None); };
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::Char { c })
            }
            &Insn::Bracket(idx) => {
                let bc = &re.brackets[idx];
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::Bracket { bc })
            }
            Insn::AsciiBracket(bitmap) => Self::run_scm_loop_impl(
                policy, input,
                pos,
                min,
                max,
                dir,
                scm::MatchByteSet { bytes: bitmap },
            ),
            Insn::MatchAny => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchAny::new())
            }
            Insn::MatchAnyExceptLineTerminator => Self::run_scm_loop_impl(
                policy, input,
                pos,
                min,
                max,
                dir,
                scm::MatchAnyExceptLineTerminator::new(),
            ),
            Insn::CharSet(chars) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::CharSet { chars })
            }
            &Insn::ByteSet2(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteArraySet(bytes))
            }
            &Insn::ByteSet3(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteArraySet(bytes))
            }
            &Insn::ByteSet4(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteArraySet(bytes))
            }
            Insn::ByteSeq1(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteSeq(bytes))
            }
            Insn::ByteSeq2(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteSeq(bytes))
            }
            Insn::ByteSeq3(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteSeq(bytes))
            }
            Insn::ByteSeq4(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteSeq(bytes))
            }
            Insn::ByteSeq5(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteSeq(bytes))
            }
            Insn::ByteSeq6(bytes) => {
                Self::run_scm_loop_impl(policy, input, pos, min, max, dir, scm::MatchByteSeq(bytes))
            }
            _ => {
                unreachable!("Missing SCM: {:?}", re.insns.iat(body));
            }
        }
    }

    // Given that ip points at a loop whose body matches exactly one character, run
    // a "single character loop". The big idea here is that we don't need to save
    // our position every iteration: we know that our loop body matches a single
    // character so we can backtrack by matching a character backwards.
    // \return the next IP, or None if the loop failed.
    #[allow(clippy::too_many_arguments)]
    fn run_scm_loop<Dir: Direction>(
        &mut self,
        input: &Input,
        dir: Dir,
        pos: &mut Input::Position,
        min: usize,
        max: usize,
        ip: IP,
        greedy: bool,
    ) -> Result<Option<IP>, Policy::Error> {
        // Oh no where is the continuation? It's one past the loop body, which is one
        // past the loop. Strap in!
        let continuation = ip + 2;
        // A greedy loop takes all it can, a non-greedy loop only its minimum until backtracking asks for more.
        let first = if greedy { max } else { min };
        let Some((min_pos, max_pos)) = Self::with_scm_loop_impl(&mut self.policy, self.re, input, *pos, min, first, dir, ip + 1)? else {
            return Ok(None);
        };

        debug_assert!(
            if Dir::FORWARD {
                min_pos <= max_pos
            } else {
                min_pos >= max_pos
            },
            "min should be <= (>=) max if cursor is tracking forwards (backwards)"
        );
        if greedy && min_pos != max_pos {
            self.push_backtrack(BacktrackInsn::GreedyLoop1Char {
                continuation,
                min: min_pos,
                max: max_pos,
            })?;
        } else if !greedy && min < max {
            self.push_backtrack(BacktrackInsn::NonGreedyLoop1Char {
                continuation,
                pos: min_pos,
                left: max - min,
            })?;
        }

        // Start at the max (min) if greedy (nongreedy).
        *pos = max_pos;
        Ok(Some(continuation))
    }

    // Run a lookaround instruction, which is either forwards or backwards
    // (according to Direction). The half-open range
    // start_group..end_group is the range of contained capture groups.
    // \return whether we matched and negate was false, or did not match but negate
    // is true.
    fn run_lookaround<Dir: Direction>(
        &mut self, input: &Input, ip: IP, pos: Input::Position,
        start_group: CaptureGroupID, end_group: CaptureGroupID, negate: bool,
    ) -> Result<bool, Policy::Error> {
        self.policy.enter_lookaround()?;
        let outcome = self.run_lookaround_inner::<Dir>(input, ip, pos, start_group, end_group, negate);
        self.policy.leave_lookaround();
        outcome
    }

    fn run_lookaround_inner<Dir: Direction>(
        &mut self, input: &Input, ip: IP, pos: Input::Position,
        start_group: CaptureGroupID, end_group: CaptureGroupID, negate: bool,
    ) -> Result<bool, Policy::Error> {
        let range = (start_group as usize)..(end_group as usize);
        let mut saved_groups = Vec::new();
        self.policy.reserve(&mut saved_groups, range.len())?;
        for group in self.s.groups.iat(range.clone()) {
            self.policy.charge(1)?;
            saved_groups.push(*group);
        }
        let mut saved_bts = Vec::new();
        Self::push_to(&mut self.policy, &mut saved_bts, BacktrackInsn::Exhausted)?;
        core::mem::swap(&mut self.bts, &mut saved_bts);
        let outcome = self.try_at_pos(*input, ip, pos, Dir::new());
        core::mem::swap(&mut self.bts, &mut saved_bts);
        self.policy.release(saved_bts);
        // A terminal inner error must propagate before assertion negation.
        let matched = outcome?.is_some();
        if matched && !negate {
            for (idx, cg) in saved_groups.iter().enumerate() {
                self.policy.charge(1)?;
                debug_assert!(idx + (start_group as usize) < MAX_CAPTURE_GROUPS);
                self.push_backtrack(BacktrackInsn::SetCaptureGroup {
                    id: (idx as CaptureGroupID) + start_group, data: *cg,
                })?;
            }
        } else {
            for (slot, saved) in range.zip(&saved_groups) {
                self.policy.charge(1)?;
                self.s.groups[slot] = *saved;
            }
        }
        self.policy.release(saved_groups);
        Ok(matched != negate)
    }

    /// What the memory knows about the attempt at `pos`. A new one is noted as failed once backtracking comes back to it.
    #[inline(always)]
    fn arrive(&mut self, input: &Input, at: usize, pos: Input::Position) -> Result<Option<Known>, Policy::Error> {
        let steps = self.policy.steps();
        let Some(memo) = self.memory.memo() else { return Ok(None) };
        let now = memo.now(steps);
        if !memo.looks(now, LOOK) { return Ok(None); }
        let row = memo.rows(at, pos, &self.s.loops).0;
        memo.bind(at, &self.s.groups, input);
        let known = memo.known(at, row, input.pos_to_offset(pos));
        if known.is_some() { memo.saves(at); return Ok(known); }
        self.push_backtrack(BacktrackInsn::Memo { at: at as u32, row, since: now as u32, pos })?;
        Ok(None)
    }

    /// Notes each place from `from` to `to` in the direction of the cursor: the first one in the row `here`, the others in
    /// `later`.
    #[allow(clippy::too_many_arguments)]
    fn note<Dir: Direction>(policy: &mut Policy, memo: &mut Memo, input: &Input, at: u32, (here, later): (u16, u16), known: Known,
        from: Input::Position, to: Input::Position) -> Result<(), Policy::Error> {
        let (at, offset) = (at as usize, input.pos_to_offset(from));
        memo.mark(at, here, known, offset, offset);
        if input.unicode() {
            // The loop does not stop inside a pair, so nothing is known about that place.
            let mut pos = from;
            while pos != to {
                policy.charge(1)?;
                let Some(next) = (if Dir::FORWARD { input.next_right_pos(pos) } else { input.next_left_pos(pos) }) else { break };
                // The search began inside this pair.
                if if Dir::FORWARD { next > to } else { next < to } { break; }
                pos = next;
                let offset = input.pos_to_offset(pos);
                memo.mark(at, later, known, offset, offset);
            }
        } else if from != to {
            let end = input.pos_to_offset(to);
            policy.charge(end.abs_diff(offset) / 64)?;
            if Dir::FORWARD { memo.mark(at, later, known, offset + 1, end); } else { memo.mark(at, later, known, end, offset - 1); }
        }
        Ok(())
    }

    /// Ends the search in the body of a lookaround with a match at `pos`. Every attempt that is still open has led to it.
    fn matched_body<Dir: Direction>(&mut self, input: &Input, pos: Input::Position) -> Result<Option<Input::Position>, Policy::Error> {
        let steps = self.policy.steps();
        if let Some(memo) = self.memory.memo() && !memo.rests(memo.now(steps)) {
            for entry in &self.bts {
                self.policy.charge(1)?;
                match *entry {
                    BacktrackInsn::Memo { at, row, pos, .. } => {
                        let offset = input.pos_to_offset(pos);
                        memo.mark(at as usize, row, Known::Succeeds, offset, offset);
                    }
                    BacktrackInsn::MemoGreedy { at, rows, min, max, .. } => Self::note::<Dir>(&mut self.policy, memo, input, at, rows, Known::Succeeds, min, max)?,
                    BacktrackInsn::MemoLazy { at, rows, from, pos, .. } => Self::note::<Dir>(&mut self.policy, memo, input, at, rows, Known::Succeeds, from, pos)?,
                    _ => {}
                }
            }
        }
        self.bts.truncate(1);
        Ok(Some(pos))
    }

    /// `run_scm_loop` for a loop without an upper bound. Each place where it can end is an attempt of its own, so it goes no
    /// further than to the first one that is known.
    #[allow(clippy::too_many_arguments)]
    fn run_scan<Dir: Direction>(&mut self, input: &Input, dir: Dir, pos: &mut Input::Position, min: usize, ip: IP, greedy: bool, at: usize,
    ) -> Result<Scan, Policy::Error> {
        let Some((min_pos, _)) = Self::with_scm_loop_impl(&mut self.policy, self.re, input, *pos, min, min, dir, ip + 1)? else { return Ok(Scan::Fails) };
        let steps = self.policy.steps();
        let Some(memo) = self.memory.memo() else { return Ok(Scan::Fails) };
        let since = memo.now(steps) as u32;
        let rows = memo.rows(at, min_pos, &self.s.loops);
        memo.bind(at, &self.s.groups, input);
        if let Some(known) = memo.known(at, rows.0, input.pos_to_offset(min_pos)) {
            memo.saves(at);
            return Ok(if known == Known::Fails { Scan::Fails } else { Scan::Succeeds });
        }
        let at32 = at as u32;
        if !greedy {
            self.push_backtrack(BacktrackInsn::MemoLazy { at: at32, rows, since, from: min_pos, pos: min_pos })?;
            *pos = min_pos;
            return Ok(Scan::Goes(ip + 2));
        }
        let (left_end, right_end) = (input.left_end(), input.right_end());
        let mut max = min_pos;
        while max != if Dir::FORWARD { right_end } else { left_end } {
            let from = input.pos_to_offset(max);
            let at_offset = |place: usize| if Dir::FORWARD { max + (place - from) } else { max - (from - place) };
            // A stretch of the text, with the nearest known place in it.
            let mut next = if Dir::FORWARD { from + 1 } else { from - 1 };
            let mut stretch = memo.next_known(at, rows.1, next, !Dir::FORWARD);
            while input.unicode() && let (place, Some(_)) = stretch {
                // A place inside a pair is only known from a search that began there. This loop does not come to it.
                if !input.inside_character(at_offset(place)) { break; }
                self.policy.charge(1)?;
                next = if Dir::FORWARD { place + 1 } else { place - 1 };
                stretch = memo.next_known(at, rows.1, next, !Dir::FORWARD);
            }
            let (place, known) = stretch;
            let most = place.abs_diff(from);
            let Some((_, end)) = Self::with_scm_loop_impl(&mut self.policy, self.re, input, max, 0, most, dir, ip + 1)? else { return Ok(Scan::Fails) };
            let taken = input.pos_to_offset(end).abs_diff(from);
            if taken >= most && let Some(known) = known {
                memo.saves(at);
                let place = at_offset(place);
                if known == Known::Succeeds {
                    Self::note::<Dir>(&mut self.policy, memo, input, at32, rows, known, min_pos, place)?;
                    return Ok(Scan::Succeeds);
                }
                max = if Dir::FORWARD { input.next_left_pos(place).map_or(min_pos, |place| place.max(min_pos)) }
                    else { input.next_right_pos(place).map_or(min_pos, |place| place.min(min_pos)) };
                break;
            }
            max = end;
            if taken < most { break; }
        }
        self.push_backtrack(BacktrackInsn::MemoGreedy { at: at32, rows, since, min: min_pos, max })?;
        *pos = max;
        Ok(Scan::Goes(ip + 2))
    }

    /// Attempt to backtrack.
    fn try_backtrack<Dir: Direction>(
        &mut self,
        input: &Input,
        ip: &mut IP,
        pos: &mut Input::Position,
        _dir: Dir,
    ) -> Result<Backtrack, Policy::Error> {
        loop {
            self.policy.charge(1)?;
            // We always have a single Exhausted instruction backstopping our stack,
            // so we do not need to check for empty bts.
            debug_assert!(!self.bts.is_empty(), "Backtrack stack should not be empty");
            let bt = match self.bts.last_mut() {
                Some(bt) => bt,
                None => rs_unreachable!("BT stack should never be empty"),
            };
            match bt {
                BacktrackInsn::Exhausted => return Ok(Backtrack::Exhausted),

                BacktrackInsn::SetPosition {
                    ip: saved_ip,
                    pos: saved_pos,
                } => {
                    *ip = *saved_ip;
                    *pos = *saved_pos;
                    self.pop_backtrack();
                    return Ok(Backtrack::Resume);
                }
                BacktrackInsn::SetLoopData { id, data } => {
                    *self.s.loops.mat(*id as usize) = *data;
                    self.pop_backtrack();
                }
                BacktrackInsn::SetCaptureGroup { id, data } => {
                    *self.s.groups.mat(*id as usize) = *data;
                    self.pop_backtrack();
                }

                &mut BacktrackInsn::EnterNonGreedyLoop {
                    ip: loop_ip,
                    orig_pos,
                    data,
                } => {
                    *ip = loop_ip + 1;
                    *pos = data.entry;
                    let loop_fields = match &self.re.insns.iat(loop_ip) {
                        Insn::EnterLoop(loop_fields) => loop_fields,
                        _ => rs_unreachable!("EnterNonGreedyLoop must point at a loop instruction"),
                    };
                    let loop_data = self.s.loops.mat(loop_fields.loop_id as usize);
                    // Need to restore the position should we backtrack out of the loop (#131).
                    *bt = BacktrackInsn::SetLoopData {
                        id: loop_fields.loop_id,
                        data: LoopData {
                            entry: orig_pos,
                            ..data
                        },
                    };
                    *loop_data = data;
                    Self::prepare_to_enter_loop(
                        &mut self.policy, &mut self.bts,
                        *pos,
                        loop_fields,
                        loop_data,
                    )?;
                    return Ok(Backtrack::Resume);
                }

                BacktrackInsn::GreedyLoop1Char {
                    continuation,
                    min,
                    max,
                } => {
                    // The match failed at the max location.
                    debug_assert!(
                        if Dir::FORWARD { max >= min } else { max <= min },
                        "max should be >= min (or <= if tracking backwards)"
                    );
                    // If min is equal to max, there is no more backtracking to be done;
                    // otherwise move opposite the direction of the cursor.
                    if *max == *min {
                        // We have backtracked this loop as far as possible.
                        self.bts.pop();
                        continue;
                    }
                    // The way back can take a pair at once in the middle of which the loop has begun.
                    let newmax = if Dir::FORWARD {
                        input.next_left_pos(*max).map(|newmax| newmax.max(*min))
                    } else {
                        input.next_right_pos(*max).map(|newmax| newmax.min(*min))
                    };
                    if let Some(newmax) = newmax {
                        *pos = newmax;
                        *max = newmax;
                    } else {
                        rs_unreachable!("Should always be able to advance since min != max")
                    }
                    *ip = *continuation;
                    return Ok(Backtrack::Resume);
                }

                BacktrackInsn::NonGreedyLoop1Char {
                    continuation,
                    pos: last,
                    left,
                } => {
                    // The match failed where the loop ended last. Move in the direction of the cursor.
                    let next = if *left == 0 {
                        None
                    } else {
                        Self::with_scm_loop_impl(&mut self.policy, self.re, input, *last, 1, 1, Dir::new(), *continuation - 1)?
                    };
                    let Some((_, next)) = next else {
                        // We have backtracked this loop as far as possible.
                        self.bts.pop();
                        continue;
                    };
                    *pos = next;
                    *last = next;
                    *left -= 1;
                    *ip = *continuation;
                    return Ok(Backtrack::Resume);
                }

                _ if !Mem::KEEPS => rs_unreachable!("Only a memory pushes the others"),
                &mut BacktrackInsn::Memo { at, row, since, pos } => {
                    self.pop_backtrack();
                    let steps = self.policy.steps();
                    let Some(memo) = self.memory.memo() else { continue };
                    let now = memo.now(steps);
                    if memo.rests(now) { continue; }
                    memo.failed(at as usize, (now as u32).wrapping_sub(since));
                    memo.bind(at as usize, &self.s.groups, input);
                    let offset = input.pos_to_offset(pos);
                    memo.mark(at as usize, row, Known::Fails, offset, offset);
                }
                BacktrackInsn::MemoGreedy { at, rows, since, min, max } => {
                    let steps = self.policy.steps();
                    let Some(memo) = self.memory.memo() else { continue };
                    let (at, row) = (*at as usize, |pos: Input::Position| if pos == *min { rows.0 } else { rows.1 });
                    let now = memo.now(steps);
                    let looks = memo.looks(now, LOOK);
                    let mut failed = *max;
                    if looks {
                        memo.bind(at, &self.s.groups, input);
                        memo.mark(at, row(failed), Known::Fails, input.pos_to_offset(failed), input.pos_to_offset(failed));
                    }
                    let next = loop {
                        if failed == *min { break None; }
                        self.policy.charge(1)?;
                        // As in `GreedyLoop1Char`.
                        let Some(next) = (if Dir::FORWARD { input.next_left_pos(failed).map(|next| next.max(*min)) }
                            else { input.next_right_pos(failed).map(|next| next.min(*min)) }) else { break None };
                        if !looks || memo.known(at, row(next), input.pos_to_offset(next)) != Some(Known::Fails) { break Some(next); }
                        failed = next;
                    };
                    let Some(next) = next else {
                        if looks { memo.failed(at, (now as u32).wrapping_sub(*since)); }
                        self.bts.pop();
                        continue;
                    };
                    *max = next;
                    *pos = next;
                    *ip = memo.ip(at) + 2;
                    return Ok(Backtrack::Resume);
                }
                &mut BacktrackInsn::MemoLazy { at, rows, since, from, pos: last } => {
                    let steps = self.policy.steps();
                    let Some(memo) = self.memory.memo() else { continue };
                    let body = memo.ip(at as usize) + 1;
                    let next = Self::with_scm_loop_impl(&mut self.policy, self.re, input, last, 1, 1, Dir::new(), body)?.map(|(_, next)| next);
                    let now = memo.now(steps);
                    let looks = memo.looks(now, LOOK_ON);
                    let known = if looks {
                        memo.bind(at as usize, &self.s.groups, input);
                        next.and_then(|next| memo.known(at as usize, rows.1, input.pos_to_offset(next)))
                    } else { None };
                    if known.is_some() { memo.saves(at as usize); }
                    match (next, known) {
                        (None, _) | (_, Some(Known::Fails)) => {
                            if looks {
                                memo.failed(at as usize, (now as u32).wrapping_sub(since));
                                Self::note::<Dir>(&mut self.policy, memo, input, at, rows, Known::Fails, from, last)?;
                            }
                            self.bts.pop();
                        }
                        (Some(next), Some(Known::Succeeds)) => {
                            Self::note::<Dir>(&mut self.policy, memo, input, at, rows, Known::Succeeds, from, next)?;
                            self.bts.pop();
                            *pos = next;
                            return Ok(Backtrack::Succeeds);
                        }
                        (Some(next), None) => {
                            *bt = BacktrackInsn::MemoLazy { at, rows, since, from, pos: next };
                            *pos = next;
                            *ip = body + 1;
                            return Ok(Backtrack::Resume);
                        }
                    }
                }
            }
        }
    }

    /// Attempt to match at a given IP and position.
    fn try_at_pos<Dir: Direction>(
        &mut self,
        inp: Input,
        mut ip: IP,
        mut pos: Input::Position,
        dir: Dir,
    ) -> Result<Option<Input::Position>, Policy::Error> {
        debug_assert!(
            self.bts.len() == 1,
            "Should be only initial exhausted backtrack insn"
        );
        // TODO: we are inconsistent about passing Input by reference or value.
        let input = &inp;
        let re = self.re;
        // These are not really loops, they are just labels that we effectively 'goto'
        // to.
        #[allow(clippy::never_loop)]
        'nextinsn: loop {
            self.policy.charge(1)?;
            'backtrack: loop {
                if let Some(at) = self.memory.memo().and_then(|memo| memo.arrives(ip)) {
                    match self.arrive(input, at, pos)? {
                        None => {}
                        Some(Known::Fails) => break 'backtrack,
                        Some(Known::Succeeds) => return self.matched_body::<Dir>(input, pos),
                    }
                }
                // Helper macro to either increment ip and go to the next insn, or backtrack.
                macro_rules! next_or_bt {
                    ($e:expr) => {
                        if $e {
                            ip += 1;
                            continue 'nextinsn;
                        } else {
                            break 'backtrack;
                        }
                    };
                }

                match re.insns.iat(ip) {
                    &Insn::Char(c) => {
                        let m = match <<Input as InputIndexer>::Element as ElementType>::try_from(c)
                        {
                            Some(c) => scm::Char { c }.matches(input, dir, &mut pos),
                            None => false,
                        };
                        next_or_bt!(m);
                    }

                    Insn::CharSet(chars) => {
                        let m = scm::CharSet { chars }.matches(input, dir, &mut pos);
                        next_or_bt!(m);
                    }

                    &Insn::ByteSet2(bytes) => {
                        next_or_bt!(scm::MatchByteArraySet(bytes).matches(input, dir, &mut pos))
                    }
                    &Insn::ByteSet3(bytes) => {
                        next_or_bt!(scm::MatchByteArraySet(bytes).matches(input, dir, &mut pos))
                    }
                    &Insn::ByteSet4(bytes) => {
                        next_or_bt!(scm::MatchByteArraySet(bytes).matches(input, dir, &mut pos))
                    }

                    Insn::ByteSeq1(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq2(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq3(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq4(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq5(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq6(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq7(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq8(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq9(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq10(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq11(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq12(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq13(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq14(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq15(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }
                    Insn::ByteSeq16(v) => {
                        next_or_bt!(cursor::try_match_lit(input, dir, &mut pos, v))
                    }

                    Insn::AsciiBracket(bitmap) => next_or_bt!(
                        scm::MatchByteSet { bytes: bitmap }.matches(input, dir, &mut pos)
                    ),

                    &Insn::Bracket(idx) => {
                        next_or_bt!(
                            scm::Bracket {
                                bc: &self.re.brackets[idx]
                            }
                            .matches(input, dir, &mut pos)
                        )
                    }

                    &Insn::PeekBracket(idx) => {
                        let mut peeked = pos;
                        next_or_bt!(
                            scm::Bracket {
                                bc: &self.re.brackets[idx]
                            }
                            .matches(input, dir, &mut peeked)
                        )
                    }

                    Insn::MatchAny => {
                        next_or_bt!(scm::MatchAny::new().matches(input, dir, &mut pos))
                    }

                    Insn::MatchAnyExceptLineTerminator => {
                        next_or_bt!(
                            scm::MatchAnyExceptLineTerminator::new().matches(input, dir, &mut pos)
                        )
                    }

                    &Insn::WordBoundary { invert } => {
                        // Copy the positions since these destructively move them.
                        let prev_wordchar = input
                            .peek_left(pos)
                            .is_some_and(Input::CharProps::is_word_char);
                        let curr_wordchar = input
                            .peek_right(pos)
                            .is_some_and(Input::CharProps::is_word_char);
                        let is_boundary = prev_wordchar != curr_wordchar;
                        next_or_bt!(is_boundary != invert)
                    }

                    &Insn::WordBoundaryUnicodeICase { invert } => {
                        let prev_wordchar = input
                            .peek_left(pos)
                            .is_some_and(Input::CharProps::is_word_char_unicode_icase);
                        let curr_wordchar = input
                            .peek_right(pos)
                            .is_some_and(Input::CharProps::is_word_char_unicode_icase);
                        let is_boundary = prev_wordchar != curr_wordchar;
                        next_or_bt!(is_boundary != invert)
                    }

                    Insn::StartOfLine { multiline } => {
                        let multiline = *multiline;
                        let matches = match input.peek_left(pos) {
                            None => true,
                            Some(c) if multiline && Input::CharProps::is_line_terminator(c) => true,
                            _ => false,
                        };
                        next_or_bt!(matches)
                    }
                    Insn::EndOfLine { multiline } => {
                        let multiline = *multiline;
                        let matches = match input.peek_right(pos) {
                            None => true, // we're at the right of the string
                            Some(c) if multiline && Input::CharProps::is_line_terminator(c) => true,
                            _ => false,
                        };
                        next_or_bt!(matches)
                    }

                    &Insn::Jump { target } => {
                        ip = target as usize;
                        continue 'nextinsn;
                    }

                    &Insn::BeginCaptureGroup(cg_idx) => {
                        let cg = self.s.groups.mat(cg_idx as usize);
                        Self::save_group(&mut self.policy, &mut self.bts, cg_idx, *cg)?;
                        if Dir::FORWARD {
                            cg.start = Some(pos);
                            debug_assert!(
                                cg.end.is_none(),
                                "Should not have already exited capture group we are entering"
                            )
                        } else {
                            cg.end = Some(pos);
                            debug_assert!(
                                cg.start.is_none(),
                                "Should not have already exited capture group we are entering"
                            )
                        }
                        next_or_bt!(true)
                    }

                    &Insn::EndCaptureGroup(cg_idx) => {
                        let cg = self.s.groups.mat(cg_idx as usize);
                        // An attempt is noted with what the groups held when it was made.
                        if Mem::KEEPS { Self::save_group(&mut self.policy, &mut self.bts, cg_idx, *cg)?; }
                        if Dir::FORWARD {
                            debug_assert!(
                                cg.start_matched(),
                                "Capture group should have been entered"
                            );
                            cg.end = Some(pos);
                        } else {
                            debug_assert!(
                                cg.end_matched(),
                                "Capture group should have been entered"
                            );
                            cg.start = Some(pos)
                        }
                        next_or_bt!(true)
                    }

                    &Insn::ResetCaptureGroup(cg_idx) => {
                        let cg = self.s.groups.mat(cg_idx as usize);
                        Self::save_group(&mut self.policy, &mut self.bts, cg_idx, *cg)?;
                        cg.reset();
                        next_or_bt!(true)
                    }

                    &Insn::BackRef {
                        group: cg_idx,
                        icase,
                    } => {
                        let cg = self.s.groups.mat(cg_idx as usize);
                        // Backreferences to a capture group that did not match always succeed (ES5
                        // 15.10.2.9).
                        // Note we may be in the capture group we are examining, e.g. /(abc\1)/.
                        let matched;
                        if let Some(orig_range) = cg.as_range() {
                            let steps = self.policy.steps();
                            matched = self.policy.backref(input, dir, orig_range, &mut pos, icase)?;
                            // It counts each unit but compares many at once.
                            if !icase && let Some(memo) = self.memory.memo() { memo.passes(self.policy.steps() - steps); }
                        } else {
                            // This group has not been exited and so the match succeeds (ES6
                            // 21.2.2.9).
                            matched = true;
                        }
                        next_or_bt!(matched)
                    }

                    &Insn::Lookahead {
                        negate,
                        start_group,
                        end_group,
                        continuation,
                    } => {
                        if self.run_lookaround::<Forward>(
                            input,
                            ip + 1,
                            pos,
                            start_group,
                            end_group,
                            negate,
                        )? {
                            ip = continuation as IP;
                            continue 'nextinsn;
                        } else {
                            break 'backtrack;
                        }
                    }

                    &Insn::Lookbehind {
                        negate,
                        start_group,
                        end_group,
                        continuation,
                    } => {
                        if self.run_lookaround::<Backward>(
                            input,
                            ip + 1,
                            pos,
                            start_group,
                            end_group,
                            negate,
                        )? {
                            ip = continuation as IP;
                            continue 'nextinsn;
                        } else {
                            break 'backtrack;
                        }
                    }

                    &Insn::Alt { secondary, starts: [left, right] } => {
                        // The end of the text has no bit.
                        let here = if left & right == ANY { ANY } else {
                            (if Dir::FORWARD { input.peek_right(pos) } else { input.peek_left(pos) }).map_or(0, |c| bit(c.as_u32()))
                        };
                        let (first, second) = (left == ANY || left & here != 0, right == ANY || right & here != 0);
                        if !first {
                            if !second { break 'backtrack; }
                            ip = secondary as IP;
                            continue 'nextinsn;
                        }
                        if !second { next_or_bt!(true); }
                        self.push_backtrack(BacktrackInsn::SetPosition {
                            ip: secondary as IP,
                            pos,
                        })?;
                        next_or_bt!(true);
                    }

                    Insn::EnterLoop(fields) => {
                        // Entering a loop, not re-entering it. The count of an earlier entry holds again if an
                        // enclosing loop goes back to it.
                        let loop_data = self.s.loops.mat(fields.loop_id as usize);
                        if loop_data.iters != 0 {
                            Self::save_loop(&mut self.policy, &mut self.bts, fields, *loop_data)?;
                            loop_data.iters = 0;
                        }
                        match self.run_loop(fields, pos, ip)? {
                            Some(next_ip) => {
                                ip = next_ip;
                                continue 'nextinsn;
                            }
                            None => {
                                break 'backtrack;
                            }
                        }
                    }

                    &Insn::LoopAgain { begin } => {
                        let act = match re.insns.iat(begin as IP) {
                            Insn::EnterLoop(fields) => self.run_loop(fields, pos, begin as IP)?,
                            _ => rs_unreachable!("EnterLoop should always refer to loop field"),
                        };
                        match act {
                            Some(next_ip) => {
                                ip = next_ip;
                                continue 'nextinsn;
                            }
                            None => break 'backtrack,
                        }
                    }

                    &Insn::Loop1CharBody {
                        min_iters,
                        max_iters,
                        greedy,
                    } => {
                        let steps = self.policy.steps();
                        if let Some(at) = self.memory.memo().and_then(|memo| memo.scans(ip).filter(|_| { let now = memo.now(steps); memo.looks(now, LOOK) })) {
                            match self.run_scan(input, dir, &mut pos, min_iters, ip, greedy, at)? {
                                Scan::Goes(next) => { ip = next; continue 'nextinsn; }
                                Scan::Fails => break 'backtrack,
                                Scan::Succeeds => return self.matched_body::<Dir>(input, pos),
                            }
                        }
                        if let Some(next_ip) = self
                            .run_scm_loop(input, dir, &mut pos, min_iters, max_iters, ip, greedy)?
                        {
                            ip = next_ip;
                            continue 'nextinsn;
                        } else {
                            break 'backtrack;
                        }
                    }

                    Insn::Goal => {
                        if self.memory.memo().is_some_and(|memo| memo.notes_match(ip)) { return self.matched_body::<Dir>(input, pos); }
                        // Keep all but the initial give-up bts.
                        self.policy.charge(self.bts.len() - 1)?;
                        self.bts.truncate(1);
                        return Ok(Some(pos));
                    }

                    Insn::JustFail => {
                        break 'backtrack;
                    }
                }
            }

            // This after the backtrack loop.
            // A break 'backtrack will jump here.
            match self.try_backtrack(input, &mut ip, &mut pos, dir)? {
                Backtrack::Resume => continue 'nextinsn,
                Backtrack::Exhausted => {
                    // We have exhausted the backtracking stack.
                    debug_assert!(self.bts.len() == 1, "Should have exhausted backtrack stack");
                    return Ok(None);
                }
                Backtrack::Succeeds => return self.matched_body::<Dir>(input, pos),
            }
        }

        // This is outside the nextinsn loop.
        // It is an error to get here.
        // Every instruction should either continue 'nextinsn, or break 'backtrack.
        {
            #![allow(unreachable_code)]
            rs_unreachable!("Should not fall to end of nextinsn loop")
        }
    }
}

#[derive(Debug)]
pub struct BacktrackExecutor<'r, Input: InputIndexer> {
    input: Input,
    matcher: MatchAttempter<'r, Input>,
}

#[cfg(feature = "utf16")]
impl<'r, Input: InputIndexer> BacktrackExecutor<'r, Input> {
    pub(crate) fn new(input: Input, matcher: MatchAttempter<'r, Input>) -> Self {
        Self { input, matcher }
    }
}

impl<Input: InputIndexer> BacktrackExecutor<'_, Input> {
    fn successful_match(&mut self, start: Input::Position, end: Input::Position) -> Match {
        // We want to simultaneously map our groups to offsets, and clear the groups.
        // A for loop is the easiest way to do this while satisfying the borrow checker.
        // TODO: avoid allocating so much.
        let mut captures = Vec::new();
        captures.reserve_exact(self.matcher.s.groups.len());
        for gd in self.matcher.s.groups.iter_mut() {
            captures.push(match gd.as_range() {
                Some(r) => Some(Range {
                    start: self.input.pos_to_offset(r.start),
                    end: self.input.pos_to_offset(r.end),
                }),
                None => None,
            });
            gd.start = None;
            gd.end = None;
        }
        Match {
            range: self.input.pos_to_offset(start)..self.input.pos_to_offset(end),
            captures,
            group_names: self.matcher.re.group_names.clone(),
        }
    }

    /// \return the next match for an anchored regex that only matches at the start.
    /// This avoids any string searching and only tries matching at the given position.
    #[cfg(not(feature = "utf16"))]
    fn next_match_anchored(
        &mut self,
        pos: Input::Position,
        next_start: &mut Option<Input::Position>,
    ) -> Option<Match> {
        let inp = self.input;
        // For anchored regexes, only try matching at the current position
        if let Some(end) = self.matcher.try_at_pos(inp, 0, pos, Forward::new()).unwrap_or_else(|never| match never {}) {
            // If we matched the empty string, we have to increment.
            if end != pos {
                *next_start = Some(end)
            } else {
                *next_start = inp.next_right_pos(end);
            }
            Some(self.successful_match(pos, end))
        } else {
            // Anchored regex failed to match at this position, no more matches
            None
        }
    }

    /// \return the next match, searching the remaining bytes using the given
    /// prefix searcher to quickly find the first potential match location.
    fn next_match_with_prefix_search<PrefixSearch: bytesearch::ByteSearcher>(
        &mut self,
        mut pos: Input::Position,
        next_start: &mut Option<Input::Position>,
        prefix_search: &PrefixSearch,
    ) -> Option<Match> {
        let inp = self.input;
        loop {
            // Find the next start location, or None if none.
            // Don't try this unless CODE_UNITS_ARE_BYTES - i.e. don't do byte searches
            // on UTF-16 or UCS2.
            if Input::CODE_UNITS_ARE_BYTES {
                pos = inp.find_bytes(pos, prefix_search)?;
            }
            if let Some(end) = self.matcher.try_at_pos(inp, 0, pos, Forward::new()).unwrap_or_else(|never| match never {}) {
                // If we matched the empty string, we have to increment.
                if end != pos {
                    *next_start = Some(end)
                } else {
                    *next_start = inp.next_right_pos(end);
                }
                return Some(self.successful_match(pos, end));
            }
            // Didn't find it at this position, try the next one.
            pos = inp.next_right_pos(pos)?;
        }
    }
}

impl<Input: InputIndexer> exec::MatchProducer for BacktrackExecutor<'_, Input> {
    type Position = Input::Position;

    fn initial_position(&self, offset: usize) -> Option<Self::Position> {
        self.input.try_move_right(self.input.left_end(), offset)
    }

    fn next_match(
        &mut self,
        pos: Input::Position,
        next_start: &mut Option<Input::Position>,
    ) -> Option<Match> {
        // When UTF-16 support is active prefix search is not used due to the different encoding.
        #[cfg(feature = "utf16")]
        return self.next_match_with_prefix_search(pos, next_start, &bytesearch::EmptyString {});

        #[cfg(not(feature = "utf16"))]
        match &self.matcher.re.start_pred {
            StartPredicate::Arbitrary => {
                self.next_match_with_prefix_search(pos, next_start, &bytesearch::EmptyString {})
            }
            StartPredicate::StartAnchored => self.next_match_anchored(pos, next_start),
            StartPredicate::ByteSet1(bytes) => {
                self.next_match_with_prefix_search(pos, next_start, bytes)
            }
            StartPredicate::ByteSet2(bytes) => {
                self.next_match_with_prefix_search(pos, next_start, bytes)
            }
            StartPredicate::ByteSet3(bytes) => {
                self.next_match_with_prefix_search(pos, next_start, bytes)
            }
            StartPredicate::ByteSeq(bytes) => {
                self.next_match_with_prefix_search(pos, next_start, bytes.as_ref())
            }
            StartPredicate::ByteBracket(bitmap) => {
                self.next_match_with_prefix_search(pos, next_start, bitmap)
            }
        }
    }
}

impl<'r, 't> exec::Executor<'r, 't> for BacktrackExecutor<'r, Utf8Input<'t>> {
    type AsAscii = BacktrackExecutor<'r, AsciiInput<'t>>;

    fn new(re: &'r CompiledRegex, text: &'t str) -> Self {
        let input = Utf8Input::new(text, re.flags.unicode);
        Self {
            input,
            matcher: MatchAttempter::new(re, input.left_end()),
        }
    }
}

impl<'r, 't> exec::Executor<'r, 't> for BacktrackExecutor<'r, AsciiInput<'t>> {
    type AsAscii = BacktrackExecutor<'r, AsciiInput<'t>>;

    fn new(re: &'r CompiledRegex, text: &'t str) -> Self {
        let input = AsciiInput::new(text, re.flags.unicode);
        Self {
            input,
            matcher: MatchAttempter::new(re, input.left_end()),
        }
    }
}

#[cfg(all(feature = "std", feature = "utf16"))]
/// Where each literal of [`SearchHints`](crate::hints::SearchHints) next is, behind the ones before it.
struct Literals<Position>([Option<(Position, Position)>; crate::hints::MAX_LITERALS]);

#[cfg(all(feature = "std", feature = "utf16"))]
impl<Position: PositionType> Literals<Position> {
    /// Moves on to a search from `from`, which is never before an earlier one. Returns whether they are all there, and
    /// where the first one is. All these calls together read the input once for each literal at most.
    fn advance<Input: crate::indexing::ControlledInput<Position = Position>>(&mut self, literals: &[crate::hints::Choice], input: &Input,
        mut from: Position, budget: &mut crate::MatchBudget<'_>) -> Result<Option<Position>, crate::MatchAbort> {
        for (choice, found) in literals.iter().zip(&mut self.0) {
            if found.is_none_or(|(start, _)| start < from) {
                let Some(start) = find_choice(choice, input, from, budget)? else { return Ok(None) };
                // A match may use another one of the list, which starts here at the earliest.
                let end = (0..choice.shortest).try_fold(start, |end, _| input.next_right_pos(end));
                *found = Some((start, end.unwrap_or(start)));
            }
            from = found.expect("found above").1;
        }
        Ok(Some(self.0[0].map_or(from, |(start, _)| start)))
    }
}

#[cfg(all(feature = "std", feature = "utf16"))]
/// The first position from `from` on that `finder` proposes and `holds` accepts. Each unit that it leaves behind
/// costs `steps`, as if a start there had been tried alone. They are charged a stretch at a time, so that the budget
/// is asked about as often as in an attempt.
fn find<Input: crate::indexing::ControlledInput>(finder: &crate::hints::Finder, steps: usize, input: &Input, from: Input::Position,
    budget: &mut crate::MatchBudget<'_>, holds: impl Fn(Input::Position) -> bool) -> Result<Option<Input::Position>, crate::MatchAbort> {
    const STRETCH: usize = 1024;
    // The next one is often near, and blocks only pay behind a few starts.
    const NEAR: usize = 8;
    let mut from = from;
    for _ in 0..NEAR {
        if holds(from) { return Ok(Some(from)); }
        budget.charge(steps)?;
        let Some(next) = input.next_right_pos(from) else { return Ok(None) };
        from = next;
    }
    let (units, offset) = (input.raw_units(), input.pos_to_offset(from));
    let mut at = offset;
    while at < units.len() {
        let end = units.len().min(at + STRETCH);
        let found = finder.find(units, at..end, &|start| holds(from + (start - offset)));
        budget.charge((found.unwrap_or(end) - at) * steps)?;
        if let Some(found) = found { return Ok(Some(from + (found - offset))); }
        at = end;
    }
    // The end of the text is a start as well.
    budget.charge(steps)?;
    Ok(None)
}

#[cfg(all(feature = "std", feature = "utf16"))]
/// The first position from `from` on where one of the strings is.
fn find_choice<Input: crate::indexing::ControlledInput>(choice: &crate::hints::Choice, input: &Input, from: Input::Position,
    budget: &mut crate::MatchBudget<'_>) -> Result<Option<Input::Position>, crate::MatchAbort> {
    find(&choice.finder, choice.literals.len(), input, from, budget, |start| {
        choice.literals.iter().any(|literal| {
            let mut end = start;
            literal.iter().all(|chars| scm::CharSet { chars }.matches(input, Forward::new(), &mut end))
        })
            // In front of a low surrogate this may be inside a pair, where only a search can start.
            && (start == from || input.next_left_pos(start).and_then(|left| input.next_right_pos(left)) == Some(start))
    })
}

#[cfg(all(feature = "std", feature = "utf16"))]
/// The first position from `pos` on where a match can start, as far as the hints tell.
#[inline(always)]
fn next_candidate<Input: crate::indexing::ControlledInput>(hints: &crate::hints::SearchHints, literals: &mut Literals<Input::Position>,
    input: &Input, mut pos: Input::Position, budget: &mut crate::MatchBudget<'_>) -> Result<Option<Input::Position>, crate::MatchAbort> {
    use crate::hints::LineStart;
    // The others tell more where there are any.
    if hints.starts != ANY && hints.first.is_none() && !hints.starts_with_literal && hints.line_start.is_none() {
        let units = &input.raw_units()[input.pos_to_offset(pos)..];
        // Half of a pair does not tell the character.
        let starts = |unit: &u16| hints.starts & bit(u32::from(*unit)) != 0 || (input.unicode() && unit & 0xf800 == 0xd800);
        let found = units.iter().position(starts);
        budget.charge(found.unwrap_or(units.len()) / 8 + 1)?;
        let Some(found) = found else { return Ok(None) };
        pos = pos + found;
    }
    if hints.literals.is_empty() && hints.first.is_none() && hints.line_start.is_none() { return Ok(Some(pos)); }
    let is_line_end = Input::CharProps::is_line_terminator;
    loop {
        if let Some(line_start) = &hints.line_start && let Some(left) = input.peek_left(pos) {
            let LineStart::Line(finder) = line_start else { return Ok(None) };
            if !is_line_end(left) {
                let holds = |end| input.peek_right(end).is_some_and(is_line_end);
                let Some(end) = find(finder, 1, input, pos, budget, holds)? else { return Ok(None) };
                pos = end + 1;
            }
        }
        let Some(literal) = literals.advance(&hints.literals, input, pos, budget)? else { return Ok(None) };
        let start = match &hints.first {
            Some(choice) => {
                let Some(start) = find_choice(choice, input, pos, budget)? else { return Ok(None) };
                start
            }
            None if hints.starts_with_literal => literal,
            None => pos,
        };
        // Without these the strings are behind the new start as well.
        if start == pos || (hints.first.is_none() && hints.line_start.is_none()) { return Ok(Some(start)); }
        pos = start;
    }
}

#[cfg(all(feature = "std", feature = "utf16"))]
/// With `anchored`, only a match that starts at `start` is tried. `memo` is the one of `re` for this text.
pub(crate) fn find_first_controlled<'r, Input: crate::indexing::ControlledInput>(
    re: &'r CompiledRegex, input: Input, start: usize, anchored: bool, budget: &mut crate::MatchBudget<'_>, memo: Option<&mut Memo>,
) -> Result<Option<crate::ControlledMatch<'r>>, crate::MatchAbort> {
    budget.search(|budget| match memo {
        Some(memo) if memo.units() == input.raw_units().len() => {
            memo.begins(budget.usage().work_units);
            let found = search_controlled(re, input, start, anchored, budget, &mut *memo);
            memo.ends(budget.usage().work_units);
            found
        }
        _ => search_controlled(re, input, start, anchored, budget, Forgets),
    })
}

#[cfg(all(feature = "std", feature = "utf16"))]
/// Where a match can start behind `pos`, from where an attempt has failed.
fn next_start<Input: crate::indexing::ControlledInput, Mem: Memory>(
    matcher: &mut MatchAttempter<'_, Input, crate::control::Checked<'_, '_>, Mem>, input: &Input, pos: Input::Position,
    leading: &crate::hints::LeadingLoop,
) -> Result<Option<Input::Position>, crate::MatchAbort> {
    let mut end = pos;
    let mut take = |insns: &[IP], max: usize| -> Result<bool, crate::MatchAbort> {
        for &ip in insns {
            let taken = MatchAttempter::<'_, Input, crate::control::Checked<'_, '_>, Mem>::with_scm_loop_impl(&mut matcher.policy, matcher.re, input, end, 1, max, Forward::new(), ip)?;
            if let Some((_, next)) = taken {
                end = next;
                return Ok(true);
            }
        }
        Ok(false)
    };
    for insns in &leading.before {
        if !take(insns, 1)? { return Ok(input.next_right_pos(pos)); }
    }
    while take(&leading.body, usize::MAX)? {}
    let Some(mut next) = input.next_right_pos(end) else { return Ok(None) };
    for _ in &leading.before {
        next = input.next_left_pos(next).expect("behind the start");
    }
    Ok(Some(next))
}

#[cfg(all(feature = "std", feature = "utf16"))]
fn search_controlled<'r, Input: crate::indexing::ControlledInput, Mem: Memory>(
    re: &'r CompiledRegex, input: Input, start: usize, anchored: bool, budget: &mut crate::MatchBudget<'_>,
    memory: Mem,
) -> Result<Option<crate::ControlledMatch<'r>>, crate::MatchAbort> {
    budget.check()?;
    let mut literals = Literals([None; crate::hints::MAX_LITERALS]);
    let first = match input.try_move_right(input.left_end(), start) {
        Some(pos) if !anchored => next_candidate(&re.hints, &mut literals, &input, pos, budget)?,
        pos => pos,
    };
    let Some(mut pos) = first else {
        budget.check()?;
        return Ok(None);
    };
    let mut matcher = MatchAttempter::try_new(re, input.left_end(), crate::control::Checked(budget), memory)?;
    loop {
        matcher.policy.0.charge(1)?;
        matcher.policy.0.reached = input.pos_to_offset(pos);
        if let Some(end) = matcher.try_at_pos(input, 0, pos, Forward::new())? {
            let mut captures = Vec::new();
            matcher.policy.0.reserve(&mut captures, matcher.s.groups.len())?;
            for group in &matcher.s.groups {
                matcher.policy.0.charge(1)?;
                captures.push(group.as_range().map(|range|
                    input.pos_to_offset(range.start)..input.pos_to_offset(range.end)));
            }
            matcher.policy.0.check()?;
            return Ok(Some(crate::ControlledMatch {
                range: input.pos_to_offset(pos)..input.pos_to_offset(end), captures,
                group_names: &re.group_names,
            }));
        }
        let next = match &re.hints.leading_loop {
            _ if anchored => None,
            Some(leading) => next_start(&mut matcher, &input, pos, leading)?,
            None => input.next_right_pos(pos),
        };
        let next = match next {
            Some(next) => next_candidate(&re.hints, &mut literals, &input, next, matcher.policy.0)?,
            None => None,
        };
        let Some(next) = next else { matcher.policy.0.check()?; return Ok(None); };
        pos = next;
    }
}


#[cfg(all(test, feature = "std", feature = "utf16"))]
mod controlled_assertion_tests {
    use super::*;
    use crate::{MatchAbort, MatchBudget, MatchLimits};
    use crate::indexing::Ucs2Input;

    #[test]
    fn positive_assertion_restoration_charges_each_saved_capture() {
        let pattern = format!("(?=(?:z{}|a))a", "()".repeat(32));
        let mut ir = crate::parse::try_parse(pattern.chars().map(u32::from), crate::Flags::default()).unwrap();
        crate::optimizer::optimize(&mut ir);
        let re = crate::emit::emit(&ir);
        let input = Ucs2Input::new(&[97], false);
        let mut budget = MatchBudget::new(MatchLimits { work_units: 120, allocation_bytes: 1_000_000, lookaround_depth: 8 }, None, None);
        let mut matcher = MatchAttempter::try_new(&re, input.left_end(), crate::control::Checked(&mut budget), Forgets).unwrap();
        // The same checked reservation helper accounts for the outer stack before
        // entry, isolating restoration work from allocator-dependent growth copies.
        matcher.policy.0.reserve(&mut matcher.bts, 32).unwrap();
        let (ip, insn) = re.insns.iter().enumerate().find(|(_, insn)| matches!(insn, Insn::Lookahead { .. })).unwrap();
        let Insn::Lookahead { start_group, end_group, negate, .. } = insn else { unreachable!() };
        let outcome = matcher.run_lookaround::<Forward>(&input, ip + 1, input.left_end(), *start_group, *end_group, *negate);
        assert_eq!(outcome, Err(MatchAbort::WorkLimit));
        assert_eq!(matcher.policy.0.usage().active_lookaround_depth, 0);
    }

    #[test]
    fn inner_abort_propagates_before_negative_assertion_result() {
        for pattern in ["(?!(?:a+)+$)", "(?<!(?:a+)+)"] {
            let mut ir = crate::parse::try_parse(pattern.chars().map(u32::from), crate::Flags::default()).unwrap();
            crate::optimizer::optimize(&mut ir);
            let re = crate::emit::emit(&ir);
            let text = [97u16; 64];
            let input = Ucs2Input::new(&text, false);
            let mut budget = MatchBudget::new(MatchLimits { work_units: 16, allocation_bytes: 1_000_000, lookaround_depth: 8 }, None, None);
            let mut matcher = MatchAttempter::try_new(&re, input.left_end(), crate::control::Checked(&mut budget), Forgets).unwrap();
            let (ip, insn) = re.insns.iter().enumerate().find(|(_, insn)| matches!(insn, Insn::Lookahead { .. } | Insn::Lookbehind { .. })).unwrap();
            let outcome = match insn {
                Insn::Lookahead { start_group, end_group, negate, .. } => matcher.run_lookaround::<Forward>(
                    &input, ip + 1, input.left_end(), *start_group, *end_group, *negate),
                Insn::Lookbehind { start_group, end_group, negate, .. } => matcher.run_lookaround::<Backward>(
                    &input, ip + 1, input.right_end(), *start_group, *end_group, *negate),
                _ => unreachable!(),
            };
            assert_eq!(outcome, Err(MatchAbort::WorkLimit), "{pattern}");
            assert_eq!(matcher.policy.0.usage().active_lookaround_depth, 0);
        }
    }
}
