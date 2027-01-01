//! What the searches of one pattern in one text have found out, so that no attempt is made twice.
//!
//! An attempt is an instruction together with a place in the text. Without a memory a loop inside a loop comes to the
//! same attempt again on every way there, which doubles the work with each character. What an attempt leads to depends
//! on nothing but the pattern, the text and the following, which therefore tells attempts apart:
//!
//! - Counted loops: how many rounds the loops around the instruction have begun. The loops decide by it whether they may
//!   go on or end. Rounds past the last one that makes a difference are alike.
//! - Loops with a round that can be empty: whether this round has taken a character, because such a loop rejects a round
//!   that took nothing.
//! - Backreferences: the text of each group that a backreference further on reads before the group is set again. Other
//!   groups only tell what was found, never whether the rest matches.
//! - Lookaround: its body is a search of its own that ends with the body, so the loops outside do not count.
//!
//! An attempt is noted as failed when backtracking comes back to it, which is after everything behind it has failed.
//! A match ends the search outside of a lookaround. Inside, it can be noted as well, where the search outside sees no
//! more of it than that there is one: the body sets no group that stays, and reads none.
//!
//! Forgetting is always safe. An attempt that is not known is made.
//!
//! Most of what a memory holds is never asked for in a pattern whose groups have another text at each place, so it keeps
//! an account of what it costs and saves. A memory that does not pay for itself rests.
use crate::cursor::Direction;
use crate::indexing::{ElementType, InputIndexer};
use crate::insn::{CompiledRegex, Insn};
use crate::position::PositionType;
use crate::types::{GroupData, LoopData};
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use core::fmt::Debug;
#[cfg(feature = "std")]
use std::collections::BTreeMap;

/// What a matcher remembers, decided when it is compiled: a search without a memory pays nothing for it.
pub(crate) trait Memory: Debug {
    const KEEPS: bool;
    fn memo(&mut self) -> Option<&mut Memo>;
}

#[derive(Debug)]
pub(crate) struct Forgets;

impl Memory for Forgets {
    const KEEPS: bool = false;
    #[inline(always)]
    fn memo(&mut self) -> Option<&mut Memo> { None }
}

impl Memory for &mut Memo {
    const KEEPS: bool = true;
    #[inline(always)]
    fn memo(&mut self) -> Option<&mut Memo> { Some(self) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Known {
    Fails,
    /// The body of the lookaround matches from here.
    Succeeds,
}

/// Is asked with all the bytes that a [`Memo`] wants to hold, which are fewer than before when it has forgotten what it
/// knew. It answers whether they may be held.
pub type Room = Box<dyn FnMut(usize) -> bool + Send>;

struct Grant(Room);
impl Debug for Grant {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { formatter.write_str("Grant") }
}

/// What the memory costs, in steps of the search that take as long: to look for an attempt and note it, the same for the next
/// place of a loop that notes its places together, to turn a point to another text of its groups, to make a page, and a list
/// of pages for each so many bytes.
pub(crate) const LOOK: u64 = 6;
pub(crate) const LOOK_ON: u64 = 2;
const TEXT: u64 = 300;
const PAGE_MADE: u64 = 400;
const LIST_BYTES: u64 = 16;
/// It may cost so many steps for each place of the text, one for every so many steps of the search, and what it saves.
const START: u64 = 16;
const SHARE: u64 = 8;
/// What it may hold while it rests and of other texts, beside what it holds from the start and a byte for each step that it
/// has saved.
const KEPT_BYTES: usize = 1 << 18;

const NONE: u32 = u32::MAX;
const WORD: usize = 64;
const PAGE_WORDS: usize = 64;
/// The places of the text that one page covers.
const PAGE: usize = PAGE_WORDS * WORD;
const PAGE_BYTES: usize = PAGE_WORDS * 8;
/// A point with more pages than this is left out. That takes counts in the thousands.
const MAX_PAGES: usize = 1 << 16;
/// A longer text of a group stands for itself by its place instead of being compared.
const MAX_KEY_UNITS: usize = 32;
/// What an entry of a map takes beside its key, about.
const KEY_WORDS: usize = 12;

/// One bit for each place of the text in each row, in pages that exist from their first bit on.
type Bits = Vec<Option<Box<[u64; PAGE_WORDS]>>>;

/// A loop around a point.
#[derive(Debug, Clone, Copy)]
struct Around {
    id: usize,
    /// The rounds that are told apart. This one and all behind it are alike.
    rounds: usize,
    /// A round can be empty.
    nullable: bool,
}

/// An instruction whose attempts are noted.
#[derive(Debug)]
struct Point {
    ip: usize,
    /// Eight times the steps that an attempt takes to fail, by the last ones.
    worth: u64,
    around: Vec<Around>,
    /// The groups that a backreference behind it reads, and whether it lies inside the group.
    refs: Vec<(usize, bool)>,
    /// Whether a match is noted too. Its row follows the one of the failures.
    succeeds: bool,
    /// The rows of `bits`.
    rows: usize,
    bits: Bits,
    /// With `refs`, `bits` belongs to this text of the groups, which was taken from `bound`, and `others` to other texts.
    key: Vec<u64>,
    bound: Vec<(usize, usize)>,
    others: BTreeMap<Vec<u64>, Bits>,
}

impl Point {
    /// What it takes at most without bits.
    fn size(&self) -> usize {
        // A bound place, and a key of a longest text for each group.
        let group = 16 + 16 + (2 + MAX_KEY_UNITS) * 8;
        core::mem::size_of::<Self>() + self.around.len() * core::mem::size_of::<Around>() + self.refs.len() * group
    }
}

/// The memory of one pattern for one text.
#[derive(Debug)]
pub struct Memo {
    /// The units of the text.
    units: usize,
    /// The pages of a row.
    pages: usize,
    /// The point of each instruction: where the search comes to it, and where it is a loop over one character that
    /// notes each of its ends.
    arrive: Vec<u32>,
    scan: Vec<u32>,
    /// The ends of lookarounds whose match is noted.
    goal: Vec<bool>,
    points: Vec<Point>,
    /// What it holds without the bits, and with them.
    base: usize,
    held: usize,
    /// There is no room for a single page.
    full: bool,
    /// The steps of all searches, without those that this one has taken by the count of its budget.
    before: u64,
    /// What it has cost and saved, and what it may cost before the next look at the account.
    cost: u64,
    saved: u64,
    granted: u64,
    /// It rests until the searches have taken so many steps.
    rest: u64,
    // Dropped last, after what it has granted.
    room: Grant,
}

fn successors(insns: &[Insn], ip: usize, mut visit: impl FnMut(usize)) {
    match &insns[ip] {
        Insn::Goal | Insn::JustFail => {}
        Insn::Jump { target } => visit(*target as usize),
        Insn::Alt { secondary, .. } => { visit(ip + 1); visit(*secondary as usize); }
        Insn::EnterLoop(fields) => { visit(ip + 1); visit(fields.exit as usize); }
        Insn::LoopAgain { begin } => {
            visit(*begin as usize + 1);
            visit(ip + 1);
        }
        Insn::Loop1CharBody { .. } => visit(ip + 2),
        Insn::Lookahead { continuation, .. } | Insn::Lookbehind { continuation, .. } => { visit(ip + 1); visit(*continuation as usize); }
        _ => visit(ip + 1),
    }
}

/// Whether the body of the loop at `begin` can come to its end without taking a character. `seen` holds the loop for which
/// an instruction was last looked at.
fn nullable(insns: &[Insn], begin: usize, end: usize, seen: &mut [usize]) -> bool {
    let mut open = vec![begin + 1];
    while let Some(ip) = open.pop() {
        if ip == end { return true; }
        if core::mem::replace(&mut seen[ip], begin) == begin { continue; }
        match &insns[ip] {
            Insn::Jump { target } => open.push(*target as usize),
            Insn::Alt { secondary, .. } => open.extend([ip + 1, *secondary as usize]),
            Insn::EnterLoop(fields) => { open.push(ip + 1); if fields.min_iters == 0 { open.push(fields.exit as usize); } }
            Insn::Loop1CharBody { min_iters, .. } => if *min_iters == 0 { open.push(ip + 2); },
            Insn::Lookahead { continuation, .. } | Insn::Lookbehind { continuation, .. } => open.push(*continuation as usize),
            Insn::LoopAgain { .. } | Insn::StartOfLine { .. } | Insn::EndOfLine { .. } | Insn::BeginCaptureGroup(_) | Insn::EndCaptureGroup(_)
                | Insn::ResetCaptureGroup(_) | Insn::BackRef { .. } | Insn::PeekBracket(_) | Insn::WordBoundary { .. }
                | Insn::WordBoundaryUnicodeICase { .. } => open.push(ip + 1),
            // Everything else takes a character or ends the search.
            _ => {}
        }
    }
    false
}

/// For each instruction the groups that a backreference behind it reads before they are set again, as bits of `groups`.
fn read_behind(insns: &[Insn], groups: &[u32]) -> Vec<u64> {
    let mut read = vec![0u64; insns.len()];
    if groups.is_empty() { return read; }
    let bit = |group: u32| groups.iter().position(|known| *known == group).map_or(0, |at| 1u64 << at);
    loop {
        let mut changed = false;
        for ip in (0..insns.len()).rev() {
            let mut behind = 0;
            successors(insns, ip, |next| behind |= read[next]);
            let here = match &insns[ip] {
                Insn::BackRef { group, .. } => behind | bit(*group),
                Insn::BeginCaptureGroup(group) | Insn::ResetCaptureGroup(group) => behind & !bit(u32::from(*group)),
                _ => behind,
            };
            changed |= read[ip] != here;
            read[ip] = here;
        }
        if !changed { return read; }
    }
}

/// The body of a lookaround, or the pattern itself.
#[derive(Clone, Copy)]
struct Body { begin: usize, end: usize, succeeds: bool }

struct OpenLoop { begin: usize, end: usize, around: Around }

impl Memo {
    /// `None` where `room` refuses what it holds from the start, or the pattern reads too many groups again.
    pub(crate) fn new(re: &CompiledRegex, units: usize, room: Room) -> Option<Self> {
        let insns = &re.insns;
        let mut groups: Vec<u32> = insns.iter().filter_map(|insn| match insn { Insn::BackRef { group, .. } => Some(*group), _ => None }).collect();
        groups.sort_unstable();
        groups.dedup();
        if groups.len() > u64::BITS as usize { return None; }
        let mut memo = Self { units, pages: units / PAGE + 1, arrive: vec![NONE; insns.len()], scan: vec![NONE; insns.len()],
            goal: vec![false; insns.len()], points: Vec::new(), base: 0, held: 0, full: false,
            before: 0, cost: 0, saved: 0, granted: 0, rest: 0, room: Grant(room) };
        // Where ways meet: the head and the end of a loop, what follows an alternation, and what follows a loop over one
        // character. Every way that is taken again leads through one of them.
        let mut arrive = vec![false; insns.len()];
        for (ip, insn) in insns.iter().enumerate() {
            match insn {
                Insn::EnterLoop(_) | Insn::LoopAgain { .. } => arrive[ip] = true,
                Insn::Jump { target } => arrive[*target as usize] = true,
                Insn::Loop1CharBody { max_iters, .. } if *max_iters < usize::MAX => arrive[ip + 2] = true,
                _ => {}
            }
        }
        let read = read_behind(insns, &groups);
        let (mut bodies, mut loops, mut open) = (vec![Body { begin: 0, end: insns.len(), succeeds: false }], Vec::<OpenLoop>::new(), Vec::new());
        let mut seen = vec![usize::MAX; insns.len()];
        for (ip, insn) in insns.iter().enumerate() {
            while bodies.last().is_some_and(|body| ip >= body.end) { bodies.pop(); }
            while loops.last().is_some_and(|open| ip > open.end) { loops.pop(); }
            let body = *bodies.last().expect("the pattern itself");
            match insn {
                Insn::Goal => memo.goal[ip] = body.succeeds,
                Insn::JustFail => {}
                Insn::Loop1CharBody { max_iters: usize::MAX, .. } => {
                    memo.scan[ip] = memo.point(ip, body, &loops, &groups, &open, read[ip]);
                    if arrive[ip] { memo.arrive[ip] = memo.point(ip, body, &loops, &groups, &open, read[ip]); }
                }
                _ if arrive[ip] => memo.arrive[ip] = memo.point(ip, body, &loops, &groups, &open, read[ip]),
                _ => {}
            }
            match insn {
                Insn::EnterLoop(fields) => {
                    let end = fields.exit as usize - 1;
                    let nullable = nullable(insns, ip, end, &mut seen);
                    let rounds = if fields.max_iters < usize::MAX { fields.max_iters } else { fields.min_iters.saturating_add(usize::from(nullable)) }.max(1);
                    loops.push(OpenLoop { begin: ip, end, around: Around { id: fields.loop_id as usize, rounds, nullable } });
                }
                Insn::Lookahead { negate, start_group, end_group, continuation } | Insn::Lookbehind { negate, start_group, end_group, continuation } => {
                    bodies.push(Body { begin: ip + 1, end: *continuation as usize, succeeds: *negate || start_group == end_group });
                }
                Insn::BeginCaptureGroup(group) => open.push(u32::from(*group)),
                Insn::EndCaptureGroup(_) => { open.pop(); }
                _ => {}
            }
        }
        memo.base = insns.len() * 9 + memo.points.iter().map(Point::size).sum::<usize>();
        memo.held = memo.base;
        (memo.room.0)(memo.base).then_some(memo)
    }

    /// Adds a point, and returns `NONE` where it would take too many pages.
    fn point(&mut self, ip: usize, body: Body, loops: &[OpenLoop], groups: &[u32], open: &[u32], read: u64) -> u32 {
        let refs: Vec<_> = groups.iter().enumerate().filter(|(at, _)| read >> at & 1 != 0).map(|(_, group)| (*group as usize, open.contains(group))).collect();
        let succeeds = body.succeeds && refs.is_empty();
        let mut rows = 1 + usize::from(succeeds);
        let mut around = Vec::new();
        for open in loops.iter().filter(|open| open.begin >= body.begin) {
            if open.around.rounds == 1 && !open.around.nullable { continue; }
            rows = rows.saturating_mul(open.around.rounds).saturating_mul(1 + usize::from(open.around.nullable));
            around.push(open.around);
            if rows.saturating_mul(self.pages) > MAX_PAGES { return NONE; }
        }
        self.points.push(Point { ip, worth: 0, around, refs, succeeds, rows, bits: Vec::new(), key: Vec::new(), bound: Vec::new(), others: BTreeMap::new() });
        self.points.len() as u32 - 1
    }

    #[cfg(all(feature = "std", feature = "utf16"))]
    pub(crate) fn units(&self) -> usize { self.units }

    /// The bytes that it holds, as its room was asked for them.
    pub fn held(&self) -> usize { self.held }

    /// A search begins whose budget has counted `steps` so far, and ends with `steps`.
    #[cfg(all(feature = "std", feature = "utf16"))]
    pub(crate) fn begins(&mut self, steps: u64) { self.before = self.before.wrapping_sub(steps); }
    #[cfg(all(feature = "std", feature = "utf16"))]
    pub(crate) fn ends(&mut self, steps: u64) { self.before = self.before.wrapping_add(steps); }

    /// The steps of all searches, when this one has come to `steps`.
    #[inline(always)]
    pub(crate) fn now(&self, steps: u64) -> u64 { self.before.wrapping_add(steps) }

    /// Leaves out steps that took no time to speak of.
    #[inline(always)]
    pub(crate) fn passes(&mut self, steps: u64) { self.before = self.before.wrapping_sub(steps); }

    #[inline(always)]
    pub(crate) fn rests(&self, now: u64) -> bool { now < self.rest }

    /// Whether it takes part, which costs so much.
    #[inline(always)]
    pub(crate) fn looks(&mut self, now: u64, cost: u64) -> bool {
        if self.rests(now) { return false; }
        self.cost += cost;
        self.cost <= self.granted || self.settle(now)
    }

    /// An attempt at the point took so many steps to fail.
    #[inline(always)]
    pub(crate) fn failed(&mut self, at: usize, steps: u32) {
        let worth = &mut self.points[at].worth;
        // A single long one tells little about the others.
        *worth = *worth - *worth / 8 + u64::from(steps).min(*worth / 2 + 64);
    }

    /// An attempt at the point was known.
    #[inline(always)]
    pub(crate) fn saves(&mut self, at: usize) { self.saved += self.points[at].worth / 8; }

    /// Whether the memory pays for itself. Otherwise it rests until its share of the steps is enough for a while. What it
    /// knows can pay later on.
    #[inline(never)]
    fn settle(&mut self, now: u64) -> bool {
        let share = START * (self.units as u64 + 1024) + now / SHARE;
        self.granted = share + self.saved;
        if self.cost + share / 16 <= self.granted { return true; }
        self.rest = now + (self.cost + share / 4 - self.granted) * SHARE;
        self.forget_much();
        false
    }

    /// Forgets all and gives its room back, where it holds more than what it knows was worth so far.
    fn forget_much(&mut self) {
        if self.held as u64 > (self.base + KEPT_BYTES) as u64 + self.saved {
            self.forget();
            (self.room.0)(self.held);
        }
    }

    fn forget(&mut self) {
        for point in &mut self.points {
            point.bits = Vec::new();
            point.others = BTreeMap::new();
        }
        self.held = self.base;
    }

    /// Takes room for `bytes` more, and forgets all it knows to get it.
    fn take(&mut self, bytes: usize) -> bool {
        if self.full { return false; }
        if !(self.room.0)(self.held + bytes) {
            self.forget();
            self.full = !(self.room.0)(self.base + bytes);
            if self.full { return false; }
        }
        self.held += bytes;
        true
    }

    #[inline(always)]
    pub(crate) fn arrives(&self, ip: usize) -> Option<usize> { let at = self.arrive[ip]; (at != NONE).then_some(at as usize) }
    #[inline(always)]
    pub(crate) fn scans(&self, ip: usize) -> Option<usize> { let at = self.scan[ip]; (at != NONE).then_some(at as usize) }
    #[inline(always)]
    pub(crate) fn notes_match(&self, ip: usize) -> bool { self.goal[ip] }
    #[inline(always)]
    pub(crate) fn ip(&self, at: usize) -> usize { self.points[at].ip }

    /// The row of the attempt at `pos` with the loops as they are, and the one of every later place of the same round.
    #[inline(always)]
    pub(crate) fn rows<Position: PositionType>(&self, at: usize, pos: Position, loops: &[LoopData<Position>]) -> (u16, u16) {
        let point = &self.points[at];
        let (mut here, mut later) = (0, 0);
        for around in &point.around {
            let data = &loops[around.id];
            let round = data.iters.clamp(1, around.rounds) - 1;
            (here, later) = (here * around.rounds + round, later * around.rounds + round);
            if around.nullable { (here, later) = (here * 2 + usize::from(data.entry == pos), later * 2); }
        }
        // Less than `MAX_PAGES`.
        if point.succeeds { (here as u16 * 2, later as u16 * 2) } else { (here as u16, later as u16) }
    }

    /// Turns the bits of the point to the text that its groups hold now.
    #[inline(always)]
    pub(crate) fn bind<Input: InputIndexer, Dir: Direction>(&mut self, at: usize, groups: &[GroupData<Input::Position>], input: &Input) {
        if !self.points[at].refs.is_empty() { self.bind_groups::<Input, Dir>(at, groups, input); }
    }

    #[inline(never)]
    fn bind_groups<Input: InputIndexer, Dir: Direction>(&mut self, at: usize, groups: &[GroupData<Input::Position>], input: &Input) {
        let point = &mut self.points[at];
        let edge = |pos: Option<Input::Position>| pos.map_or(usize::MAX, |pos| input.pos_to_offset(pos));
        // Inside a group only the edge where it was entered counts. The other one can be left from an earlier way.
        let now = |&(group, open): &(usize, bool)| {
            let GroupData { start, end } = groups[group];
            (edge(start.filter(|_| !open || Dir::FORWARD)), edge(end.filter(|_| !open || !Dir::FORWARD)))
        };
        if point.bound.len() == point.refs.len() && point.refs.iter().zip(&point.bound).all(|(group, bound)| now(group) == *bound) { return; }
        self.cost += TEXT;
        point.bound.clear();
        point.bound.extend(point.refs.iter().map(now));
        let mut key = Vec::new();
        for (&(group, open), &(start, end)) in point.refs.iter().zip(&point.bound) {
            let Some(range) = groups[group].as_range().filter(|_| !open) else { key.extend([0, start as u64, end as u64]); continue };
            if end - start > MAX_KEY_UNITS { key.extend([1, start as u64, end as u64]); continue; }
            key.extend([2, (end - start) as u64]);
            let mut pos = range.start;
            while pos < range.end {
                let Some(c) = input.next_right(&mut pos) else { break };
                key.push(u64::from(c.as_u32()));
            }
        }
        if key == point.key { return; }
        self.forget_much();
        let point = &mut self.points[at];
        let old = core::mem::replace(&mut point.key, key);
        let bits = core::mem::take(&mut point.bits);
        point.bits = point.others.remove(&point.key).unwrap_or_default();
        if !bits.is_empty() { point.others.insert(old, bits); }
    }

    #[inline(always)]
    fn has(&self, at: usize, row: usize, offset: usize) -> bool {
        self.points[at].bits.get(row * self.pages + offset / PAGE).and_then(Option::as_ref)
            .is_some_and(|page| page[offset / WORD % PAGE_WORDS] >> (offset % WORD) & 1 != 0)
    }

    #[inline(always)]
    pub(crate) fn known(&self, at: usize, row: u16, offset: usize) -> Option<Known> {
        if self.has(at, row as usize, offset) { return Some(Known::Fails); }
        (self.points[at].succeeds && self.has(at, row as usize + 1, offset)).then_some(Known::Succeeds)
    }

    /// The nearest known place of the row from `offset` on, or back from it with `backward`. It looks through the page of
    /// `offset` only and returns the last place of it where none is known.
    pub(crate) fn next_known(&self, at: usize, row: u16, offset: usize, backward: bool) -> (usize, Option<Known>) {
        let (page, point) = (offset / PAGE, &self.points[at]);
        let last = if backward { page * PAGE } else { page * PAGE + PAGE - 1 };
        let words = |row: usize| point.bits.get(row * self.pages + page).and_then(Option::as_deref);
        let (fails, good) = (words(row as usize), if point.succeeds { words(row as usize + 1) } else { None });
        if fails.is_none() && good.is_none() { return (last, None); }
        let mut word = offset / WORD % PAGE_WORDS;
        let mut mask = if backward { u64::MAX >> (WORD - 1 - offset % WORD) } else { u64::MAX << (offset % WORD) };
        loop {
            let (fails, good) = (fails.map_or(0, |page| page[word]), good.map_or(0, |page| page[word]));
            let found = (fails | good) & mask;
            if found != 0 {
                let bit = if backward { WORD - 1 - found.leading_zeros() as usize } else { found.trailing_zeros() as usize };
                return (page * PAGE + word * WORD + bit, Some(if fails >> bit & 1 != 0 { Known::Fails } else { Known::Succeeds }));
            }
            if word == if backward { 0 } else { PAGE_WORDS - 1 } { return (last, None); }
            mask = u64::MAX;
            if backward { word -= 1; } else { word += 1; }
        }
    }

    /// Notes each place from `first` to `last`, both included.
    pub(crate) fn mark(&mut self, at: usize, row: u16, known: Known, first: usize, last: usize) {
        let mut row = row as usize;
        if known == Known::Succeeds {
            if !self.points[at].succeeds { return; }
            row += 1;
        }
        for page in first / PAGE..=last / PAGE {
            let Some(bits) = self.page(at, row * self.pages + page) else { return };
            let (low, high) = (first.max(page * PAGE) - page * PAGE, last.min(page * PAGE + PAGE - 1) - page * PAGE);
            for (word, bits) in bits.iter_mut().enumerate().take(high / WORD + 1).skip(low / WORD) {
                let (from, to) = (low.max(word * WORD) % WORD, high.min(word * WORD + WORD - 1) % WORD);
                *bits |= u64::MAX << from & u64::MAX >> (WORD - 1 - to);
            }
        }
    }

    /// The page, made where it is not there yet, or `None` without room for it.
    #[inline(always)]
    fn page(&mut self, at: usize, index: usize) -> Option<&mut [u64; PAGE_WORDS]> {
        if self.points[at].bits.get(index).is_none_or(Option::is_none) && !self.add_page(at, index) { return None; }
        self.points[at].bits[index].as_deref_mut()
    }

    #[inline(never)]
    fn add_page(&mut self, at: usize, index: usize) -> bool {
        let pages = self.points[at].rows * self.pages;
        // The list of the pages, and the key under which it is put away.
        let list = pages * core::mem::size_of::<Option<Box<u64>>>() + (self.points[at].key.len() + KEY_WORDS) * 8;
        loop {
            let new = self.points[at].bits.is_empty();
            self.cost += PAGE_MADE + if new { list as u64 / LIST_BYTES } else { 0 };
            if !self.take(PAGE_BYTES + if new { list } else { 0 }) { return false; }
            let point = &mut self.points[at];
            if new { point.bits.resize_with(pages, || None); }
            if !point.bits.is_empty() {
                point.bits[index] = Some(Box::new([0; PAGE_WORDS]));
                return true;
            }
            // The list was forgotten for the page, so it takes room for both. Now nothing is left to forget.
            self.held -= PAGE_BYTES;
        }
    }
}

#[cfg(all(test, feature = "std", feature = "utf16"))]
mod tests {
    use super::*;
    use crate::{MatchBudget, MatchLimits, Range, Regex};
    use std::sync::{Arc, Mutex};

    type Found = Option<(Range, Vec<Option<Range>>)>;

    fn limits(work_units: u64) -> MatchLimits { MatchLimits { work_units, allocation_bytes: 1 << 26, lookaround_depth: 64 } }

    /// With whether it reads characters instead of units.
    struct Pattern(Regex, bool);

    impl Pattern {
        fn new(pattern: &str, flags: &str) -> Self { Self(Regex::with_flags(pattern, flags).unwrap(), flags.contains('u')) }
    }

    fn plain(Pattern(regex, unicode): &Pattern, text: &[u16], start: usize, anchored: bool) -> Found {
        let budget = &mut MatchBudget::new(limits(10_000_000), None, None);
        let found = match (*unicode, anchored) {
            (true, false) => regex.find_first_from_utf16_controlled(text, start, budget),
            (true, true) => regex.find_at_utf16_controlled(text, start, budget),
            (false, false) => regex.find_first_from_ucs2_controlled(text, start, budget),
            (false, true) => regex.find_at_ucs2_controlled(text, start, budget),
        };
        found.unwrap().map(|found| (found.range, found.captures))
    }

    /// The result of a search with a memory, and its steps.
    fn remembering(Pattern(regex, unicode): &Pattern, text: &[u16], start: usize, anchored: bool, memo: &mut Memo) -> (Found, u64) {
        let mut budget = MatchBudget::new(limits(10_000_000), None, None);
        let found = regex.find_with_memo(text, start, anchored, *unicode, memo, &mut budget).unwrap();
        (found.map(|found| (found.range, found.captures)), budget.usage().work_units)
    }

    fn units(text: &str) -> Vec<u16> { text.encode_utf16().collect() }

    /// Searches from every place find the same with one memory for all of them: from the back, and from the front after each
    /// other one.
    fn agrees_units(pattern: &str, flags: &str, text: &[u16]) {
        let regex = Pattern::new(pattern, flags);
        let expected: Vec<[Found; 2]> = (0..=text.len()).map(|start| [true, false].map(|anchored| plain(&regex, text, start, anchored))).collect();
        let back = (0..=text.len()).rev().collect();
        let first = if text.len() < 20 { 0..=text.len() } else { 0..=0 };
        for starts in core::iter::once::<Vec<usize>>(back).chain(first.map(|first| core::iter::once(first).chain(0..=text.len()).collect())) {
            let mut memo = regex.0.memo(text.len(), Box::new(|_| true)).unwrap();
            assert!(!memo.points.is_empty(), "{pattern}");
            for start in starts {
                for (anchored, expected) in [true, false].into_iter().zip(&expected[start]) {
                    assert_eq!(remembering(&regex, text, start, anchored, &mut memo).0, *expected, "{pattern} in {text:?} from {start}");
                }
            }
        }
    }

    fn agrees(pattern: &str, flags: &str, text: &str) { agrees_units(pattern, flags, &units(text)); }

    #[test]
    fn attempts_in_another_round_of_a_loop_are_not_the_same() {
        // With two characters less a third round is missing.
        agrees("(?:aa|a){3}b", "", "aaaab");
        agrees("(?:aa|a){2,3}?b", "", "aaaaaab");
        agrees("a($){2,3}", "", "aa");
        agrees("(?:(?:aa|a){2}c|(?:a|aa){3}b){2}", "", "aaacaaaab");
        // Past the least number of rounds only an empty one is another.
        agrees("(?:a|)+b", "", "aab");
        agrees("()+b", "", "ab");
        agrees("(?:$){2,}", "", "aa");
        agrees("(?:(b)*)*", "", "abba");
        agrees("(?:(|a))+", "", "aa");
        agrees("(?:(a)?)*", "", "aaab");
        agrees("(?:(?:a)*)*[ab]", "", "aaa");
        agrees("(a*?)*", "", "aaa");
        agrees("(?:(?=(a|b))|a|ab){2,}c", "", "aabababc");
    }

    #[test]
    fn attempts_with_another_text_in_a_group_that_is_read_again_are_not_the_same() {
        agrees(r"(a|)\1", "", "a");
        agrees(r"(a+)b*\1$", "", "aaabbaa");
        // Read behind a lookaround, inside it, in the next round of a loop, and in front of the group.
        agrees(r"(.|(a){2,}?)(?=$)\2", "", "aaaa");
        agrees(r"(a|$)(?<=(|a))\1", "", "a");
        agrees(r"(a|aa)a*(?=b*\1)c", "", "aaabaac");
        agrees(r"(([ab]|)|ab)([ab]\2){2,}$", "", "baababab");
        agrees(r"\2((b){1,2}|.)\1(\2[ab]){2,}", "", "aabbbaa");
        // The group is open, set back to what it was, and not set at all.
        agrees(r"(a|)a\1", "", "aaaa");
        agrees(r"(?:(a)|b)*(?:a|b)*\1c", "", "ababbabac");
        // Texts that are too long to compare them, of the same length.
        agrees(r"(?:b|)([ab]{40})[^]*\1$", "", &format!("b{0}axb{0}", "a".repeat(39)));
    }

    #[test]
    fn a_memory_that_rests_in_the_middle_of_a_search_notes_nothing_for_another_text() {
        let mut random = 1_u64;
        let mut below = |most: u64| {
            random = random.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
            (random >> 33) % most
        };
        // Lazy loops, greedy ones, and other points that read a group again.
        for (pattern, text) in [(r"(?:(?:(a*?)(.*?))*\2){2,}", "abaabbbabba"), (r"(?:(?:aa)*(a*?))+?\1$", "abaaaa"),
            (r"(?:(?:(a*?)b*)*?\1)*$", "bbbabbaaaaabb"), (r"(?:(?:(a*)(.*))+?)+(?:\1\1)?\1", "bbaaabbbaab")] {
            let (regex, text) = (Pattern::new(pattern, ""), units(text));
            let expected: Vec<Found> = (0..=text.len()).map(|start| plain(&regex, &text, start, true)).collect();
            for _ in 0..100 {
                let mut memo = regex.0.memo(text.len(), Box::new(|_| true)).unwrap();
                for start in (0..=text.len()).rev() {
                    // It rests for the first steps, and again after a few notes, when attempts are still open.
                    let now = memo.now(0);
                    memo.rest = now + below(40);
                    memo.cost = START * (memo.units as u64 + 1024) + now / SHARE + memo.saved;
                    memo.granted = memo.cost + below(6000);
                    assert_eq!(remembering(&regex, &text, start, true, &mut memo).0, expected[start], "{pattern} from {start}");
                }
            }
        }
    }

    #[test]
    fn a_lookaround_finds_its_groups_and_a_negative_one_that_reads_its_own_is_made_again() {
        agrees("(?=(a)*)", "", "baaa");
        agrees("(?=(?:(a)|b)*c)[ab]", "", "ababc");
        agrees("(?<=(?:(a)|b)*)c", "", "cababc");
        agrees("(?:(?=(?:a|b)*c)[ab])+", "", "ababcab");
        agrees("(?:(?!(?:a|b)*?d)[abc])+", "", "ababcabdab");
        agrees("(?<=(?:a|b)+)[^]", "", "ababcab");
        agrees("(?<!(?:a|b)+?)[^]", "", "ababcab");
        // From the back the body matches at first with another text at the same place.
        agrees(r"(?!(?:(a|ba)x*\1)+c)[^]", "", "baababac");
    }

    #[test]
    fn a_loop_over_one_character_notes_the_places_where_it_can_end() {
        for quantifier in ["*", "+", "{2,}", "*?", "+?", "{2,}?"] {
            agrees(&format!("(?:a{quantifier}b?)+c"), "", "aaabaaabaaac");
            agrees(&format!("(?:(?=a{quantifier}b)a)+"), "", "aaaabaaa");
            agrees(&format!("(?<=b(?:ca|a{quantifier})+)b"), "", "abcaaacaabaab");
        }
        // Places in several pages, with the end of one and the beginning of the next.
        for length in [PAGE - 1, PAGE, PAGE + 1, 2 * PAGE + 70] {
            let text = units(&format!("{}b{}c", "a".repeat(length), "a".repeat(length)));
            let end = text.len();
            for (pattern, last, until) in [("(?:a+|ab)+c", end - 2, end), ("(?:a+?|ab)+?c", end - 2, end), ("(?:(?=a*b)a|b)+", length, length + 1),
                ("(?:(?=[^b]*?b)a|b)+", length, length + 1), ("(?<=^(?:a+|b)+)c", end - 1, end), ("(?<=^(?:a+?|b)+?)c", end - 1, end)] {
                let regex = Pattern::new(pattern, "");
                let mut memo = regex.0.memo(text.len(), Box::new(|_| true)).unwrap();
                for start in [end - 1, length + 1, length, length - 1, 64, 63, 1, 0] {
                    // At the `b` only the loops that name it alone go on.
                    let found = start <= last && (start != length || !pattern.contains("ab")) && (last != end - 1 || start == last);
                    assert_eq!(remembering(&regex, &text, start, true, &mut memo).0.map(|found| found.0), found.then_some(start..until), "{pattern} in {length} from {start}");
                }
            }
        }
    }

    #[test]
    fn a_place_inside_a_pair_is_none_where_a_character_is_a_pair() {
        let (high, low) = (0xd83d, 0xde00);
        for pattern in [r"(?:[^a])*?\ude00", r"(?:.)*?\ude00[^a]", r"(?:.*a?)+\ude00", r"(?:\u{1f600}+|a)*\ude00", r"(?<=\ud83d(?:[^]*a?)+)a", r"(?:(?=.*\ude00)[^])+"] {
            agrees_units(pattern, "u", &[high, low, low, 97, high, low, 97, high, high, low, 97, low]);
            agrees_units(pattern, "u", &[high, low, high, low, high, low, 97, low]);
            agrees_units(pattern, "", &[high, low, low, 97, high, low, 97]);
        }
        // From inside the pair the loop ends at once, which does not hold from the front of it.
        agrees_units(r"[\u{1f600}a]*b", "u", &[high, low, 98]);
    }

    #[test]
    fn the_steps_grow_with_the_text_and_not_with_the_ways_through_it() {
        for (pattern, text, end) in [
            ("(?:a+)+$", "aaaa", "!"),
            ("(?:a+?)+?$", "aaaa", "!"),
            (r"(?:\w+\s*)+[^\w\s]", "one two ", ""),
            ("(?:a|b|ab)*[^ab]", "abba", ""),
            ("(?:a?){5,}[^a]", "aaaa", ""),
            // The body of a lookaround that matches, and one that fails, at each character.
            ("(?:(?=(?:a|b)*[^ab])[ab])+$", "abba", "!"),
            ("(?:(?!(?:a|b)*$)[ab])+$", "abba", "!"),
            ("(?:(?<=^[ab]*)[ab])+$", "abba", "!"),
            (r"(a|b)(?:[ab]+ ?)+\1$", "ab ba ", "!"),
        ] {
            let regex = Pattern::new(pattern, "");
            // The pattern itself does not tell that the text has no match.
            let steps = [1000, 2000].map(|times| {
                let text = units(&(text.repeat(times) + end));
                let mut memo = regex.0.memo(text.len(), Box::new(|_| true)).unwrap();
                let (found, steps) = remembering(&regex, &text, 0, false, &mut memo);
                assert_eq!(found, None, "{pattern}");
                assert!((text.len() as u64..200 * text.len() as u64).contains(&steps), "{pattern}: {steps} steps in {} units", text.len());
                // Everything is known now.
                assert!(remembering(&regex, &text, 1, false, &mut memo).1 < steps, "{pattern}");
                steps
            });
            assert!(steps[1] < 4 * steps[0], "{pattern}: {steps:?}");
        }
    }

    #[test]
    fn a_count_that_is_too_large_to_tell_its_rounds_apart_leaves_the_rest_of_the_pattern_its_memory() {
        let regex = Pattern::new("(?:(?=(?:a|b)*[^ab])[ab]){70000,}", "");
        let text = units(&("ab".repeat(150) + "!"));
        let mut memo = regex.0.memo(text.len(), Box::new(|bytes| bytes < 1 << 20)).unwrap();
        let (found, steps) = remembering(&regex, &text, 0, false, &mut memo);
        // From each place the rounds up to the end, and the lookahead once from each place instead of in each round.
        assert!(found.is_none() && steps < 50 * (text.len() * text.len()) as u64, "{steps}");
        assert!(memo.held() < 1 << 16, "{}", memo.held());
    }

    /// Words that do not come again.
    fn words(count: usize) -> String { (1..=count as u64).map(|at| format!("{:010x} ", at.pow(5).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 24)).collect() }

    #[test]
    fn a_memory_that_does_not_pay_for_itself_rests_and_holds_little() {
        for (pattern, text, most) in [
            // Another text in the group at each place, with a row for each round.
            (r"(\w{10}) (?:\w+ ){1,40}?\1", words(2000), 300_000),
            (r"([^ ]{8,} )(?=[^]*\1)", words(100), 24_000),
            // A place in another round each time.
            (r"(?:\w{10} ){1,400}?#", words(1000) + &";".repeat(20_000) + "#", 600_000),
            // One text, whose attempts are all noted once.
            (r"^(.+)$(?=[^]*^\1$)", words(300).replace(' ', "\n"), 24_000),
            // Attempts that are known again and cheap, among dear ones that are not.
            (r"(?:[^]|[^](?![0-3])|[^](?![0-3])|[^](?![0-3]))(?:([0-3]\w{6})(?=[^]*\1;)|#)", words(100).replace(' ', ""), 24_000),
        ] {
            let (regex, text) = (Pattern::new(pattern, "m"), units(&text));
            let asked = Arc::new(Mutex::new(Vec::new()));
            let room = asked.clone();
            let mut memo = regex.0.memo(text.len(), Box::new(move |bytes| { room.lock().unwrap().push(bytes); true })).unwrap();
            assert_eq!(remembering(&regex, &text, 0, false, &mut memo).0, None, "{pattern}");
            let asked = asked.lock().unwrap();
            assert!(memo.rest > 0 && *asked.last().unwrap() == memo.held && asked.len() < 5000, "{pattern}: {} times", asked.len());
            assert!(asked.iter().all(|bytes| *bytes < most), "{pattern}: {} bytes", asked.iter().max().unwrap());
        }
    }

    #[test]
    fn a_memory_that_rests_comes_back_for_what_pays_later_on() {
        let regex = Pattern::new(r"(?=\w)(?:(\w{8,}) (?:\w+ ){1,40}?\1|(?:z+)+;)", "");
        let text = units(&(words(500) + &"z".repeat(1000)));
        let mut memo = regex.0.memo(text.len(), Box::new(|_| true)).unwrap();
        assert_eq!(remembering(&regex, &text, 0, false, &mut memo).0, None);
        assert!(memo.rest > 0);
    }

    #[test]
    fn a_memory_counts_the_steps_of_its_searches_without_the_units_of_backreferences() {
        let text = units(&"ab".repeat(1000));
        for (flags, left_out) in [("", true), ("i", false)] {
            let regex = Pattern::new(r"(\w{60})(?:[^]{1,7})*?\1;", flags);
            let mut memo = regex.0.memo(text.len(), Box::new(|_| true)).unwrap();
            let mut budget = MatchBudget::new(limits(10_000_000), None, None);
            for start in [1000, 1200] { assert!(regex.0.find_with_memo(&text, start, true, false, &mut memo, &mut budget).unwrap().is_none()); }
            let (now, steps) = (memo.now(0), budget.usage().work_units);
            assert!(if left_out { now < steps / 2 } else { now == steps }, "{now} of {steps}");
        }
    }

    #[test]
    fn a_memory_keeps_to_its_room_and_finds_the_same_without_enough_of_it() {
        let (short, long) = (units("one two three one"), units(&("one two three ".repeat(1500) + "one")));
        for pattern in [r"(?:\w+\s*)+[^\w\s]", r"(t|two)(?:\w+\s?){2,}\1$", r"(?:(?=(?:\w+\s*)*[^\w\s])\w|o)+[^\w\s]"] {
            let (regex, text) = (Pattern::new(pattern, ""), &short);
            let asked = Arc::new(Mutex::new(Vec::new()));
            let room = |most: usize| -> Room {
                let asked = asked.clone();
                asked.lock().unwrap().clear();
                Box::new(move |bytes| { asked.lock().unwrap().push(bytes); bytes <= most })
            };
            let base = regex.0.memo(text.len(), room(usize::MAX)).unwrap().held();
            assert_eq!(*asked.lock().unwrap(), [base]);
            assert!(regex.0.memo(text.len(), room(base - 1)).is_none());
            // No room for one page, for one or two, and for some, which are forgotten for others.
            for pages in [0, 2, 3, 4] {
                let most = base + pages * PAGE_BYTES;
                let mut memo = regex.0.memo(text.len(), room(most)).unwrap();
                for start in [4, 0] {
                    assert_eq!(remembering(&regex, text, start, false, &mut memo).0, plain(&regex, text, start, false), "{pattern} in {pages} pages");
                    assert!(memo.held() <= most && (pages == 0) == (memo.held() == base), "{pattern}: {} of {pages} pages", memo.held() - base);
                }
            }
            // With half of the room that it takes, it gives up what it has more than once.
            let mut all = regex.0.memo(long.len(), room(usize::MAX)).unwrap();
            let found = remembering(&regex, &long, 0, false, &mut all).0;
            let most = all.held() / 2;
            let mut memo = regex.0.memo(long.len(), room(most)).unwrap();
            assert_eq!(remembering(&regex, &long, 0, false, &mut memo).0, found, "{pattern}");
            let asked = asked.lock().unwrap();
            assert!(memo.held() <= most && asked.windows(2).filter(|asked| asked[1] < asked[0]).count() > 1, "{pattern}");
        }
    }
}
