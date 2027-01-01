//! What a controlled search reads from the program, to leave out attempts that cannot match.
use crate::insn::{Insn, MAX_CHAR_SET_LENGTH};
use crate::types::IP;
use core::ops::Range;

/// A character as its case variants, the first one repeated.
pub(crate) type Chars = [u32; MAX_CHAR_SET_LENGTH];
pub(crate) type Literal = Vec<Chars>;

/// A longer list or string only says more than is needed here.
pub(crate) const MAX_LITERALS: usize = 8;
const MAX_LITERAL_CHARS: usize = 32;

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchHints {
    /// Strings that every match consumes one behind the other, one of each list.
    pub literals: Vec<Choice>,
    /// Every match starts with one of the first list of `literals`.
    pub starts_with_literal: bool,
    /// Other strings of which every match starts with one.
    pub first: Option<Choice>,
    /// Where every match starts because of a `^`.
    pub line_start: Option<LineStart>,
    pub leading_loop: Option<LeadingLoop>,
    /// The characters that a match can start with, as `first::bit`s.
    pub starts: u64,
}

#[derive(Debug, Clone)]
pub(crate) enum LineStart {
    Text,
    /// The start of the text or behind one of the characters found here.
    Line(Finder),
}

#[derive(Debug, Clone)]
pub(crate) struct Choice {
    pub literals: Vec<Literal>,
    /// How many characters the shortest one has.
    pub shortest: usize,
    pub finder: Finder,
}

impl Choice {
    fn new(literals: Vec<Literal>) -> Self {
        Self { shortest: literals.iter().map(Vec::len).min().unwrap_or(0), finder: Finder::new(&literals), literals }
    }

    fn heap_size(&self) -> usize {
        core::mem::size_of::<Self>() + self.finder.heap_size()
            + self.literals.iter().map(|literal| core::mem::size_of_val(literal.as_slice()) + core::mem::size_of::<Literal>()).sum::<usize>()
    }
}

/// Finds where one of some strings can start, sixteen starts at once.
#[derive(Debug, Clone)]
pub(crate) struct Finder(Vec<Probe>);

/// Two characters of a string that tell most places without it.
#[derive(Debug, Clone, Copy)]
struct Probe([Unit; 2]);

/// A unit so far behind the start of a string: with the bits of `mask` it is `value`.
#[derive(Debug, Clone, Copy)]
struct Unit { offset: usize, mask: u16, value: u16 }

const BLOCK: usize = 2 * lanes::COUNT;
/// How far behind a start the units of a probe are at most.
const REACH: usize = 16;

impl Finder {
    fn new(literals: &[Literal]) -> Self { Self(literals.iter().map(|literal| Probe::new(literal)).collect()) }

    fn heap_size(&self) -> usize { core::mem::size_of_val(self.0.as_slice()) }

    /// The first of `starts` where a string can start and that `holds` accepts. It is asked wherever `units` has one
    /// of the strings, and at some places more.
    pub fn find(&self, units: &[u16], starts: Range<usize>, holds: &dyn Fn(usize) -> bool) -> Option<usize> {
        match self.0.len() {
            0..=1 => self.find_among::<1>(units, starts, holds),
            2 => self.find_among::<2>(units, starts, holds),
            3..=4 => self.find_among::<4>(units, starts, holds),
            _ => self.find_among::<MAX_LITERALS>(units, starts, holds),
        }
    }

    #[inline(never)]
    fn find_among<const N: usize>(&self, units: &[u16], starts: Range<usize>, holds: &dyn Fn(usize) -> bool) -> Option<usize> {
        let probes: [_; N] = core::array::from_fn(|index| {
            let Probe(ends) = self.0[index.min(self.0.len() - 1)];
            ends.map(|end| (end.offset % REACH, lanes::splat(end.mask), lanes::splat(end.value)))
        });
        for at in starts.clone().step_by(BLOCK) {
            let mut found = match units[at..].first_chunk() {
                Some(window) => block(&probes, window),
                None => {
                    let (rest, mut window) = (&units[at..], [0; BLOCK + REACH]);
                    window[..rest.len()].copy_from_slice(rest);
                    block(&probes, &window)
                }
            };
            while found != 0 {
                let start = at + found.trailing_zeros() as usize / lanes::BITS;
                if start >= starts.end { return None; }
                if holds(start) { return Some(start); }
                found &= found - 1;
            }
        }
        None
    }
}

/// The bits of the starts among the first [`BLOCK`] units where one of the probes agrees.
#[inline(always)]
fn block<const N: usize>(probes: &[[(usize, lanes::Lanes, lanes::Lanes); 2]; N], window: &[u16; BLOCK + REACH]) -> u64 {
    let mut found = [lanes::splat(0); 2];
    for ends in probes {
        for (half, found) in found.iter_mut().enumerate() {
            let [first, second] = ends.map(|(offset, mask, value)| {
                let units = window[offset + half * lanes::COUNT..].first_chunk().expect("in the window");
                lanes::eq(lanes::and(lanes::load(units), mask), value)
            });
            *found = lanes::or(*found, lanes::and(first, second));
        }
    }
    lanes::bits(found)
}

impl Probe {
    /// The first character, and the last one in reach that differs from it.
    fn new(literal: &Literal) -> Self {
        let (mut units, mut offset) = (Vec::new(), 0);
        let mut add = |offset, variants: [u16; MAX_CHAR_SET_LENGTH]| {
            let mask = variants.iter().fold(u16::MAX, |mask, unit| mask & !(unit ^ variants[0]));
            if offset < REACH { units.push(Unit { offset, mask, value: variants[0] & mask }); }
        };
        for chars in literal {
            let pairs = chars.map(|c| match c.checked_sub(0x1_0000) {
                None => (c as u16, None),
                Some(c) => (0xd800 | (c >> 10) as u16, Some(0xdc00 | (c & 0x3ff) as u16)),
            });
            add(offset, pairs.map(|(unit, _)| unit));
            offset += 1;
            if pairs.iter().all(|(_, low)| low.is_some()) {
                add(offset, pairs.map(|(_, low)| low.unwrap_or(0)));
                offset += 1;
            } else if pairs.iter().any(|(_, low)| low.is_some()) {
                // The variants have different lengths, so the distance of what follows is not known.
                break;
            }
        }
        let first = units[0];
        Self([first, *units.iter().rfind(|unit| unit.value != first.value).unwrap_or(&first)])
    }
}

/// Eight units in a vector register. Each comparison fills the units that are equal with ones.
#[cfg(all(target_arch = "x86_64", not(feature = "prohibit-unsafe")))]
mod lanes {
    // SAFETY of each call here: SSE2 is part of the architecture, and only `load` reads memory, the 16 bytes of
    // `units`, which need no alignment.
    use core::arch::x86_64::*;
    pub type Lanes = __m128i;
    pub const COUNT: usize = 8;
    /// The bits of one unit in [`bits`].
    pub const BITS: usize = 1;
    #[inline(always)]
    pub fn load(units: &[u16; COUNT]) -> __m128i { unsafe { _mm_loadu_si128(units.as_ptr().cast()) } }
    #[inline(always)]
    pub fn splat(unit: u16) -> __m128i { unsafe { _mm_set1_epi16(unit as i16) } }
    #[inline(always)]
    pub fn eq(a: __m128i, b: __m128i) -> __m128i { unsafe { _mm_cmpeq_epi16(a, b) } }
    #[inline(always)]
    pub fn and(a: __m128i, b: __m128i) -> __m128i { unsafe { _mm_and_si128(a, b) } }
    #[inline(always)]
    pub fn or(a: __m128i, b: __m128i) -> __m128i { unsafe { _mm_or_si128(a, b) } }
    /// One bit for each unit that is filled.
    #[inline(always)]
    pub fn bits([low, high]: [__m128i; 2]) -> u64 { unsafe { _mm_movemask_epi8(_mm_packs_epi16(low, high)) as u32 as u64 } }
}

#[cfg(all(target_arch = "aarch64", not(feature = "prohibit-unsafe")))]
mod lanes {
    // SAFETY of each call here: NEON is part of the architecture, and only `load` reads memory, the 16 bytes of `units`.
    use core::arch::aarch64::*;
    pub type Lanes = uint16x8_t;
    pub const COUNT: usize = 8;
    pub const BITS: usize = 4;
    #[inline(always)]
    pub fn load(units: &[u16; COUNT]) -> uint16x8_t { unsafe { vld1q_u16(units.as_ptr()) } }
    #[inline(always)]
    pub fn splat(unit: u16) -> uint16x8_t { unsafe { vdupq_n_u16(unit) } }
    #[inline(always)]
    pub fn eq(a: uint16x8_t, b: uint16x8_t) -> uint16x8_t { unsafe { vceqq_u16(a, b) } }
    #[inline(always)]
    pub fn and(a: uint16x8_t, b: uint16x8_t) -> uint16x8_t { unsafe { vandq_u16(a, b) } }
    #[inline(always)]
    pub fn or(a: uint16x8_t, b: uint16x8_t) -> uint16x8_t { unsafe { vorrq_u16(a, b) } }
    #[inline(always)]
    pub fn bits([low, high]: [uint16x8_t; 2]) -> u64 {
        let nibbles = unsafe {
            let bytes = vcombine_u8(vmovn_u16(low), vmovn_u16(high));
            vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(bytes))))
        };
        nibbles & 0x1111_1111_1111_1111
    }
}

#[cfg(any(feature = "prohibit-unsafe", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod lanes {
    pub const COUNT: usize = 8;
    pub const BITS: usize = 1;
    pub type Lanes = [u16; COUNT];
    #[inline(always)]
    pub fn load(units: &Lanes) -> Lanes { *units }
    #[inline(always)]
    pub fn splat(unit: u16) -> Lanes { [unit; COUNT] }
    #[inline(always)]
    pub fn eq(a: Lanes, b: Lanes) -> Lanes { core::array::from_fn(|unit| if a[unit] == b[unit] { u16::MAX } else { 0 }) }
    #[inline(always)]
    pub fn and(a: Lanes, b: Lanes) -> Lanes { core::array::from_fn(|unit| a[unit] & b[unit]) }
    #[inline(always)]
    pub fn or(a: Lanes, b: Lanes) -> Lanes { core::array::from_fn(|unit| a[unit] | b[unit]) }
    #[inline(always)]
    pub fn bits(halves: [Lanes; 2]) -> u64 {
        halves.iter().flatten().rev().fold(0, |bits, unit| bits << 1 | u64::from(unit & 1))
    }
}

/// The loop of any number of single characters that starts the program, unless a backreference could tell where it
/// started. An attempt that fails has then tried what follows the loop at every place up to its end, so an attempt
/// whose loop starts among them fails as well. Each character is the instructions of which one matches it.
#[derive(Debug, Clone)]
pub(crate) struct LeadingLoop {
    /// The characters in front of the loop.
    pub before: Vec<Vec<IP>>,
    pub body: Vec<IP>,
}

const MAX_BEFORE: usize = 32;
const MAX_ALTERNATIVES: usize = 16;

impl LeadingLoop {
    fn new(insns: &[Insn]) -> Option<Self> {
        if insns.iter().any(|insn| matches!(insn, Insn::BackRef { .. })) { return None; }
        let (mut ip, mut before) = (0, Vec::new());
        while before.len() < MAX_BEFORE {
            let end = match insns.get(ip)? {
                Insn::BeginCaptureGroup(_) | Insn::EndCaptureGroup(_) => {
                    ip += 1;
                    continue;
                }
                Insn::Loop1CharBody { max_iters: usize::MAX, .. } => return Some(Self { before, body: vec![ip + 1] }),
                Insn::EnterLoop(fields) if fields.max_iters == usize::MAX => {
                    let body = one_character(insns, ip + 1, fields.exit as IP - 1)?;
                    return Some(Self { before, body });
                }
                &Insn::Alt { secondary, .. } => branch_end(insns, secondary as IP)?,
                _ => ip + 1,
            };
            before.push(one_character(insns, ip, end)?);
            ip = end;
        }
        None
    }

    fn heap_size(&self) -> usize {
        core::iter::once(&self.body).chain(&self.before)
            .map(|insns| core::mem::size_of_val(insns.as_slice()) + core::mem::size_of::<Vec<IP>>()).sum()
    }
}

/// Where the branches of an alternation meet again. The first one ends with a jump there.
fn branch_end(insns: &[Insn], secondary: IP) -> Option<IP> {
    match insns[secondary - 1] {
        Insn::Jump { target } => Some(target as IP),
        _ => None,
    }
}

/// The instructions of which one matches the character, if `ip..end` always consumes one.
fn one_character(insns: &[Insn], ip: IP, end: IP) -> Option<Vec<IP>> {
    let (mut found, mut parts) = (Vec::new(), vec![(ip, end)]);
    while let Some((mut ip, end)) = parts.pop() {
        while matches!(insns.get(ip), Some(Insn::BeginCaptureGroup(_) | Insn::ResetCaptureGroup(_))) { ip += 1; }
        match insns.get(ip)? {
            Insn::Char(_) | Insn::CharSet(_) | Insn::Bracket(_) | Insn::AsciiBracket(_) | Insn::MatchAny
                | Insn::MatchAnyExceptLineTerminator => {
                found.push(ip);
                ip += 1;
            }
            &Insn::Alt { secondary, .. } => {
                let meet = branch_end(insns, secondary as IP)?;
                parts.extend([(ip + 1, secondary as IP - 1), (secondary as IP, meet)]);
                ip = meet;
            }
            _ => return None,
        }
        while ip < end && matches!(insns[ip], Insn::EndCaptureGroup(_)) { ip += 1; }
        if ip != end || found.len() + parts.len() > MAX_ALTERNATIVES { return None; }
    }
    Some(found)
}

/// The strings that `ip..end` always consumes, as in [`SearchHints::literals`], and those of which it starts with one.
/// Without `lists` an alternation gives none.
fn needed(insns: &[Insn], mut ip: IP, end: IP, lists: bool) -> (Vec<Vec<Literal>>, Option<Vec<Literal>>) {
    let (mut found, mut starts, mut consumed, mut literal) = (Vec::new(), None, false, Literal::new());
    while found.len() < MAX_LITERALS {
        let (mut list, mut first) = (None, None);
        let next = match insns[..end].get(ip) {
            Some(&Insn::Char(c)) => {
                literal.push([c; MAX_CHAR_SET_LENGTH]);
                ip += 1;
                continue;
            }
            Some(&Insn::CharSet(chars)) => {
                literal.push(chars);
                ip += 1;
                continue;
            }
            // These consume nothing.
            Some(Insn::BeginCaptureGroup(_) | Insn::EndCaptureGroup(_) | Insn::StartOfLine { .. } | Insn::EndOfLine { .. }
                | Insn::WordBoundary { .. } | Insn::WordBoundaryUnicodeICase { .. } | Insn::PeekBracket(_)) => {
                ip += 1;
                continue;
            }
            Some(&Insn::Lookahead { continuation, .. } | &Insn::Lookbehind { continuation, .. }) => {
                ip = continuation as IP;
                continue;
            }
            Some(Insn::Bracket(_) | Insn::AsciiBracket(_) | Insn::MatchAny | Insn::MatchAnyExceptLineTerminator
                | Insn::BackRef { .. }) => Some(ip + 1),
            Some(Insn::Loop1CharBody { .. }) => Some(ip + 2),
            Some(Insn::EnterLoop(fields)) => Some(fields.exit as IP),
            Some(&Insn::Alt { secondary, .. }) => {
                let meet = branch_end(insns, secondary as IP);
                if lists { (list, first) = meet.and_then(|meet| one_of(insns, ip, meet)).unzip(); }
                meet
            }
            _ => None,
        };
        if !literal.is_empty() {
            literal.truncate(MAX_LITERAL_CHARS);
            let literal = vec![core::mem::take(&mut literal)];
            if !consumed { starts = Some(literal.clone()); }
            found.push(literal);
            consumed = true;
        }
        if !consumed { starts = first.flatten(); }
        consumed = true;
        found.extend(list);
        let Some(next) = next else { break };
        ip = next;
    }
    found.truncate(MAX_LITERALS);
    (found, starts)
}

/// Strings of which the alternation `ip..end` always consumes one, if there is one for every branch, and strings of
/// which it starts with one.
fn one_of(insns: &[Insn], ip: IP, end: IP) -> Option<(Vec<Literal>, Option<Vec<Literal>>)> {
    let (mut found, mut starts, mut parts) = (Vec::new(), Some(Vec::new()), vec![(ip, end)]);
    while let Some((ip, end)) = parts.pop() {
        if found.len() + parts.len() >= MAX_LITERALS { return None; }
        match insns[..end].get(ip) {
            Some(&Insn::Alt { secondary, .. }) if branch_end(insns, secondary as IP) == Some(end) => {
                parts.extend([(ip + 1, secondary as IP - 1), (secondary as IP, end)]);
            }
            _ => {
                let (literals, first) = needed(insns, ip, end, false);
                found.push(literals.into_iter().flatten().max_by_key(Vec::len)?);
                starts = starts.zip(first).map(|(starts, first)| [starts, first].concat());
            }
        }
    }
    Some((found, starts))
}

fn line_start(insns: &[Insn]) -> Option<LineStart> {
    let mut ip = 0;
    loop {
        match insns.get(ip)? {
            Insn::BeginCaptureGroup(_) | Insn::EndCaptureGroup(_) | Insn::WordBoundary { .. } | Insn::WordBoundaryUnicodeICase { .. }
                | Insn::PeekBracket(_) => ip += 1,
            &Insn::Lookahead { continuation, .. } | &Insn::Lookbehind { continuation, .. } => ip = continuation as IP,
            Insn::StartOfLine { multiline: false } => return Some(LineStart::Text),
            Insn::StartOfLine { multiline: true } => {
                return Some(LineStart::Line(Finder::new(&[vec![[0x0a, 0x0d, 0x0a, 0x0a]], vec![[0x2028, 0x2029, 0x2028, 0x2028]]])));
            },
            _ => return None,
        }
    }
}

impl SearchHints {
    pub fn new(insns: &[Insn], starts: u64) -> Self {
        let (literals, first) = needed(insns, 0, insns.len(), true);
        let starts_with_literal = first.is_some() && first.as_ref() == literals.first();
        Self { literals: literals.into_iter().map(Choice::new).collect(), starts_with_literal,
            first: first.filter(|_| !starts_with_literal).map(Choice::new), line_start: line_start(insns),
            leading_loop: LeadingLoop::new(insns), starts }
    }

    pub fn heap_size(&self) -> usize {
        self.literals.iter().chain(&self.first).map(Choice::heap_size).sum::<usize>()
            + match &self.line_start { Some(LineStart::Line(finder)) => finder.heap_size(), _ => 0 }
            + self.leading_loop.as_ref().map_or(0, LeadingLoop::heap_size)
    }
}
