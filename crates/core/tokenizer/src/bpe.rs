use crate::vocabulary::{Vocabulary, NONE};
use fancy_regex::Regex;
use std::{cmp::Reverse, collections::BinaryHeap};

/// Byte pair encoding of the pieces a pattern splits a text into, with the IDs tiktoken-rs returns.
pub(crate) struct Bpe { vocabulary: Vocabulary<'static>, pattern: Regex }

/// A part of a piece, found by its first byte: the first byte of the part before it, its end, and the rank of the token
/// it forms with the part after it.
struct Part { before: usize, end: usize, joined: u32 }

type Queue = BinaryHeap<Reverse<(u32, usize)>>;

impl Bpe {
    pub(crate) fn new(layout: &'static [u8], count: usize, pattern: &str) -> Self { let _span = risunest_ir::span!("tokens.load");
        Self { vocabulary: Vocabulary::new(layout, count), pattern: Regex::new(pattern).expect("a constant pattern") }
    }

    pub(crate) fn encode(&self, text: &str) -> Vec<u32> { let _span = risunest_ir::hot!("tokens.encode");
        let (mut ids, mut parts, mut queue) = (Vec::new(), Vec::new(), Queue::new());
        for piece in self.pattern.find_iter(text) {
            let piece = piece.expect("the text has no run past the bound").as_str().as_bytes();
            match self.vocabulary.rank(piece) {
                NONE => self.merge(piece, &mut parts, &mut queue, &mut ids),
                rank => ids.push(rank),
            }
        }
        ids
    }

    /// Joins the two neighbours that form the token of the lowest rank, the leftmost of equal ones, until none do.
    fn merge(&self, piece: &[u8], parts: &mut Vec<Part>, queue: &mut Queue, ids: &mut Vec<u32>) {
        parts.clear();
        parts.extend((0..piece.len()).map(|at| Part { before: at.wrapping_sub(1), end: at + 1, joined: NONE }));
        let join = |parts: &mut [Part], queue: &mut Queue, at: usize| {
            let end = parts[at].end;
            let rank = if end < piece.len() { self.vocabulary.rank(&piece[at..parts[end].end]) } else { NONE };
            parts[at].joined = rank;
            if rank != NONE { queue.push(Reverse((rank, at))); }
        };
        for at in 0..piece.len() { join(parts, queue, at); }
        while let Some(Reverse((rank, at))) = queue.pop() {
            // One of the two parts was joined with another since.
            if parts[at].joined != rank { continue; }
            let next = parts[at].end;
            let end = parts[next].end;
            (parts[at].end, parts[next].joined) = (end, NONE);
            if end < piece.len() { parts[end].before = at; }
            join(parts, queue, at);
            if at > 0 { let before = parts[at].before; join(parts, queue, before); }
        }
        let mut at = 0;
        while at < piece.len() {
            ids.push(self.vocabulary.rank(&piece[at..parts[at].end]));
            at = parts[at].end;
        }
    }
}
