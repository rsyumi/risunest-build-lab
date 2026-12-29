//! What a controlled search reads from the program, to leave out attempts that cannot match.
use crate::insn::{Insn, MAX_CHAR_SET_LENGTH};
use crate::types::IP;

/// A character as its case variants, the first one repeated.
pub(crate) type Chars = [u32; MAX_CHAR_SET_LENGTH];
pub(crate) type Literal = Vec<Chars>;

/// A longer list or string only says more than is needed here.
pub(crate) const MAX_LITERALS: usize = 8;
const MAX_LITERAL_CHARS: usize = 32;

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchHints {
    /// Strings that every match consumes one behind the other, one of each list.
    pub literals: Vec<Vec<Literal>>,
    /// Every match starts with the first of `literals`, a list of one.
    pub starts_with_literal: bool,
    pub leading_loop: Option<LeadingLoop>,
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
                &Insn::Alt { secondary } => branch_end(insns, secondary as IP)?,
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
            &Insn::Alt { secondary } => {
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

/// The strings that `ip..end` always consumes, as in [`SearchHints::literals`], and whether it starts with the first.
/// Without `lists` an alternation gives none.
fn needed(insns: &[Insn], mut ip: IP, end: IP, lists: bool) -> (Vec<Vec<Literal>>, bool) {
    let (mut found, mut starts, mut consumed, mut literal) = (Vec::new(), false, false, Literal::new());
    while found.len() < MAX_LITERALS {
        let mut list = None;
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
            Some(&Insn::Alt { secondary }) => {
                let meet = branch_end(insns, secondary as IP);
                if lists { list = meet.and_then(|meet| one_of(insns, ip, meet)); }
                meet
            }
            _ => None,
        };
        if !literal.is_empty() {
            starts |= !consumed;
            literal.truncate(MAX_LITERAL_CHARS);
            found.push(vec![core::mem::take(&mut literal)]);
        }
        consumed = true;
        found.extend(list);
        let Some(next) = next else { break };
        ip = next;
    }
    found.truncate(MAX_LITERALS);
    (found, starts)
}

/// Strings of which the alternation `ip..end` always consumes one, if there is one for every branch.
fn one_of(insns: &[Insn], ip: IP, end: IP) -> Option<Vec<Literal>> {
    let (mut found, mut parts) = (Vec::new(), vec![(ip, end)]);
    while let Some((ip, end)) = parts.pop() {
        if found.len() + parts.len() >= MAX_LITERALS { return None; }
        match insns[..end].get(ip) {
            Some(&Insn::Alt { secondary }) if branch_end(insns, secondary as IP) == Some(end) => {
                parts.extend([(ip + 1, secondary as IP - 1), (secondary as IP, end)]);
            }
            _ => found.push(needed(insns, ip, end, false).0.into_iter().flatten().max_by_key(Vec::len)?),
        }
    }
    Some(found)
}

impl SearchHints {
    pub fn new(insns: &[Insn]) -> Self {
        let (literals, starts_with_literal) = needed(insns, 0, insns.len(), true);
        Self { literals, starts_with_literal, leading_loop: LeadingLoop::new(insns) }
    }

    pub fn heap_size(&self) -> usize {
        self.literals.iter().map(|list| core::mem::size_of::<Vec<Literal>>()
            + list.iter().map(|literal| core::mem::size_of_val(literal.as_slice()) + core::mem::size_of::<Literal>()).sum::<usize>()).sum::<usize>()
            + self.leading_loop.as_ref().map_or(0, LeadingLoop::heap_size)
    }
}
