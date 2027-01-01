//! Token counts kept from send to send, for the tokenizers that run in this process. A tokenizer's artifact is part of
//! the build (`Artifact::verify` refuses other bytes), so its ID names it for as long as the process runs.

use risunest_ir::Text;
use risunest_tokenizer::id::TokenizerId;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, mem, sync::{Mutex, MutexGuard, PoisonError}};

/// How many counts a generation holds, which a `HashMap` keeps in about 400 KiB (200 on a phone).
const GENERATION: usize = if cfg!(any(target_os = "android", target_os = "ios")) { 7_168 } else { 14_336 };

/// The tokenizer and the first half of the text's SHA-256, so that no text is kept.
type Key = (TokenizerId, [u8; 16]);

fn digest(text: &Text) -> [u8; 16] {
    let mut hash = Sha256::new();
    // The first byte tells UTF-8 from UTF-16, which alone can hold an isolated surrogate.
    match text.as_unicode() {
        Some(value) => { hash.update([0u8]); hash.update(value); }
        None => {
            hash.update([1u8]);
            let (mut buffer, mut filled) = ([0; 1024], 0);
            for unit in text.units() {
                buffer[filled..filled + 2].copy_from_slice(&unit.to_le_bytes());
                filled += 2;
                if filled == buffer.len() { hash.update(buffer); filled = 0; }
            }
            hash.update(&buffer[..filled]);
        }
    }
    let mut half = [0; 16];
    half.copy_from_slice(&hash.finalize()[..16]);
    half
}

/// Two generations: a count that is found moves to the recent one, and a full recent one replaces the older.
#[derive(Default)]
struct Generations { recent: HashMap<Key, u32>, older: HashMap<Key, u32> }

impl Generations {
    fn find(&mut self, key: &Key, limit: usize) -> Option<u32> {
        if let Some(count) = self.recent.get(key) { return Some(*count); }
        let count = self.older.remove(key)?;
        self.keep(*key, count, limit);
        Some(count)
    }

    fn keep(&mut self, key: Key, count: u32, limit: usize) {
        if self.recent.len() >= limit {
            mem::swap(&mut self.recent, &mut self.older);
            self.recent.clear();
        }
        self.recent.insert(key, count);
    }
}

pub(super) struct KeptCounts { limit: usize, generations: Mutex<Generations> }

impl Default for KeptCounts {
    fn default() -> Self { Self::with_limit(GENERATION) }
}

impl KeptCounts {
    fn with_limit(limit: usize) -> Self { Self { limit, generations: Mutex::default() } }

    fn lock(&self) -> MutexGuard<'_, Generations> { self.generations.lock().unwrap_or_else(PoisonError::into_inner) }

    /// The count of `text` under `tokenizer`, from `count` unless it is kept. An error is not kept. The lock is held for
    /// neither the hash nor the count, so two sends that meet a new text at once both count it.
    pub(super) fn get<E>(&self, tokenizer: TokenizerId, text: &Text, count: impl FnOnce() -> Result<u32, E>) -> Result<u32, E> {
        let key = (tokenizer, digest(text));
        let kept = self.lock().find(&key, self.limit);
        if let Some(kept) = kept { return Ok(kept); }
        let counted = count()?;
        self.lock().keep(key, counted, self.limit);
        Ok(counted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::{Budget, Limits};
    use std::convert::Infallible;

    fn budget() -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1, max_text_units: 1 << 16, max_values: 1, max_depth: 1,
            max_work: 1 << 20 }, Default::default()).unwrap()
    }

    fn kept(counts: &KeptCounts, id: TokenizerId, text: &Text) -> Option<u32> { counts.get(id, text, || Err(())).ok() }

    #[test]
    fn a_count_is_found_only_for_its_tokenizer_and_its_exact_text() {
        let budget = budget();
        let units = |units: [u16; 2]| Text::from_units(&units.repeat(600), &budget).unwrap();
        let texts = [
            // The bytes of these units are those of the next text in UTF-8.
            units([0xd841, 0x4180]), Text::from_str(&"A\u{600}A".repeat(600), &budget).unwrap(),
            // Two isolated halves, and what an encoder reads in place of each.
            units([0xd841, 0x41]), units([0xd842, 0x41]), units([0xfffd, 0x41]),
        ];
        assert!(texts[0].as_unicode().is_none());
        let counts = KeptCounts::default();
        let cases = [TokenizerId::Cl100kBase, TokenizerId::O200kBase].into_iter().flat_map(|id| texts.iter().map(move |text| (id, text)));
        for (number, (id, text)) in (0..).zip(cases.clone()) {
            // A failed count is not kept.
            assert_eq!(kept(&counts, id, text), None, "{number}");
            assert_eq!(counts.get(id, text, || Ok::<_, Infallible>(number)), Ok(number));
        }
        for (number, (id, text)) in (0..).zip(cases) { assert_eq!(kept(&counts, id, text), Some(number)); }
    }

    #[test]
    fn old_counts_make_room_and_used_ones_stay() {
        let budget = budget();
        let text = |number: u32| Text::from_str(&number.to_string(), &budget).unwrap();
        let counts = KeptCounts::with_limit(4);
        for number in 0..40 {
            counts.get(TokenizerId::Claude, &text(number), || Ok::<_, Infallible>(number)).unwrap();
            assert_eq!(kept(&counts, TokenizerId::Claude, &text(0)), Some(0), "{number}");
        }
        let left: Vec<u32> = (0..40).filter(|number| kept(&counts, TokenizerId::Claude, &text(*number)).is_some()).collect();
        assert!(left.len() <= 8 && left.ends_with(&[38, 39]), "{left:?}");
    }
}
