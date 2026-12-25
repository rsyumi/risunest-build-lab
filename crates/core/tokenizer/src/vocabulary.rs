//! A tiktoken vocabulary laid out for reading in place: the build script writes it and the binary holds it, so it takes no
//! heap memory and no time to load.

/// A rank takes the low bits of a slot and part of the token's hash the rest, so most lookups of an unknown token end
/// without comparing bytes.
const RANK_BITS: u32 = 18;
/// No token: a free slot, or bytes that are not a token.
pub(crate) const NONE: u32 = u32::MAX;

fn hash(token: &[u8]) -> u64 {
    let mut hash = token.len() as u64;
    for chunk in token.chunks(8) {
        let word = chunk.iter().rev().fold(0, |word, byte| word << 8 | u64::from(*byte));
        hash = (hash ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 32;
    }
    hash
}

fn word(words: &[u8], index: usize) -> u32 { u32::from_le_bytes(words[index * 4..][..4].try_into().expect("four bytes")) }

/// Where each token ends, the slots of the ranks by hash, and the tokens in the order of their ranks.
#[derive(Clone, Copy)]
pub(crate) struct Vocabulary<'a> { ends: &'a [u8], slots: &'a [u8], tokens: &'a [u8] }

impl<'a> Vocabulary<'a> {
    /// The layout [`write`] made of `count` tokens.
    pub(crate) fn new(layout: &'a [u8], count: usize) -> Self {
        let (ends, rest) = layout.split_at(count * 4);
        let (slots, tokens) = rest.split_at(slot_count(count) * 4);
        Self { ends, slots, tokens }
    }

    fn token(&self, rank: usize) -> &'a [u8] {
        let start = if rank == 0 { 0 } else { word(self.ends, rank - 1) as usize };
        &self.tokens[start..word(self.ends, rank) as usize]
    }

    /// The rank of `token`, or [`NONE`].
    pub(crate) fn rank(&self, token: &[u8]) -> u32 {
        let (hash, mask) = (hash(token), self.slots.len() / 4 - 1);
        let mut at = hash as usize & mask;
        loop {
            let slot = word(self.slots, at);
            if slot == NONE { return NONE; }
            let rank = slot & ((1 << RANK_BITS) - 1);
            if slot >> RANK_BITS == tag(hash) && self.token(rank as usize) == token { return rank; }
            at = (at + 1) & mask;
        }
    }
}

fn tag(hash: u64) -> u32 { (hash >> (32 + RANK_BITS)) as u32 }
fn slot_count(count: usize) -> usize { (count * 2).next_power_of_two() }

/// Lays out `tokens`, which stand in the order of their ranks.
#[allow(dead_code)]
pub(crate) fn write(tokens: &[Vec<u8>]) -> Vec<u8> {
    // The rank whose slot would read as free is out of reach.
    assert!(tokens.len() < 1 << RANK_BITS);
    let mut slots = vec![NONE; slot_count(tokens.len())];
    let (mut ends, mut end) = (Vec::new(), 0);
    for (rank, token) in tokens.iter().enumerate() {
        let hash = hash(token);
        let mut at = hash as usize & (slots.len() - 1);
        while slots[at] != NONE { at = (at + 1) & (slots.len() - 1); }
        slots[at] = tag(hash) << RANK_BITS | rank as u32;
        end += token.len() as u32;
        ends.push(end);
    }
    let words = ends.into_iter().chain(slots).flat_map(u32::to_le_bytes);
    words.chain(tokens.concat()).collect()
}
