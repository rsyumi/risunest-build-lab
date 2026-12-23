//! What a controlled search reads from the program, to leave out attempts that cannot match.
use crate::insn::{Insn, MAX_CHAR_SET_LENGTH};
use crate::types::IP;

/// A character as its case variants, the first one repeated.
pub(crate) type Chars = [u32; MAX_CHAR_SET_LENGTH];

/// A longer list or string only says more than is needed here.
pub(crate) const MAX_LITERALS: usize = 8;
const MAX_LITERAL_CHARS: usize = 32;

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchHints {
    /// Strings that every match consumes, one behind the other.
    pub literals: Vec<Vec<Chars>>,
    /// Every match starts with the first of `literals`.
    pub starts_with_literal: bool,
    /// The loop of any number of single characters that starts the program, unless a backreference could tell where
    /// it started. An attempt that fails has then tried what follows the loop behind each of the characters it ran
    /// over, so an attempt from one of them fails as well.
    pub leading_loop: Option<IP>,
}

impl SearchHints {
    pub fn new(insns: &[Insn]) -> Self {
        let mut hints = Self::default();
        let first = insns.iter().take_while(|insn| matches!(insn, Insn::BeginCaptureGroup(_))).count();
        if matches!(insns.get(first), Some(Insn::Loop1CharBody { max_iters: usize::MAX, .. }))
            && !insns.iter().any(|insn| matches!(insn, Insn::BackRef { .. })) {
            hints.leading_loop = Some(first);
        }
        let (mut ip, mut consumed, mut literal) = (0, false, Vec::new());
        while hints.literals.len() < MAX_LITERALS {
            let next = match insns.get(ip) {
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
                // The first branch ends with a jump behind the second one.
                Some(&Insn::Alt { secondary }) => match insns[secondary as IP - 1] {
                    Insn::Jump { target } => Some(target as IP),
                    _ => None,
                },
                _ => None,
            };
            if !literal.is_empty() {
                hints.starts_with_literal |= !consumed;
                literal.truncate(MAX_LITERAL_CHARS);
                hints.literals.push(core::mem::take(&mut literal));
            }
            consumed = true;
            let Some(next) = next else { break };
            ip = next;
        }
        hints
    }

    pub fn heap_size(&self) -> usize {
        self.literals.iter().map(|literal| core::mem::size_of_val(literal.as_slice()) + core::mem::size_of::<Vec<Chars>>()).sum()
    }
}
