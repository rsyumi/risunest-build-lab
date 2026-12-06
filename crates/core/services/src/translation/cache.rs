//! The session cache of finished translations (`translationCacheKey`, `rememberTranslation` and the `ByteBudgetLru`
//! behind them in `src/ts/translator/translator.ts` and `src/ts/util/byteBudgetLru.ts`).

use super::Db;
use crate::js::{json_string, utf16, Units};
use risunest_ir::{Budget, Error};
use std::collections::{BTreeMap, HashMap};

/// Where a session keeps its translations. Keys and values are UTF-16 code units.
pub trait TranslationCache {
    /// The value under `key`, which becomes the most recently used.
    fn get(&mut self, key: &[u16]) -> Option<Units>;
    fn set(&mut self, key: Units, value: Units);
}

/// `ByteBudgetLru` with the translation cost `(key.length + value.length) * 2 + 32`: an entry costing more than the
/// budget is not kept, and the least recently used entries leave until the rest fit. TS makes a new one when the runtime
/// performance profile changes, with 16 MiB on the normal profile and 4 MiB on the low-spec one.
#[derive(Debug, Default)]
pub struct ByteBudgetCache {
    max_bytes: usize,
    retained: usize,
    tick: u64,
    entries: HashMap<Units, (Units, u64)>,
    order: BTreeMap<u64, Units>,
}

fn cost(key: &[u16], value: &[u16]) -> usize { (key.len() + value.len()) * 2 + 32 }

impl ByteBudgetCache {
    pub fn new(max_bytes: usize) -> Self { Self { max_bytes, ..Self::default() } }

    fn touch(&mut self, key: &[u16]) {
        self.tick += 1;
        if let Some((_, used)) = self.entries.get_mut(key) {
            let owned = self.order.remove(used).unwrap_or_else(|| key.to_vec());
            *used = self.tick;
            self.order.insert(self.tick, owned);
        }
    }
}

impl TranslationCache for ByteBudgetCache {
    fn get(&mut self, key: &[u16]) -> Option<Units> {
        let value = self.entries.get(key)?.0.clone();
        self.touch(key);
        Some(value)
    }

    fn set(&mut self, key: Units, value: Units) {
        let bytes = cost(&key, &value);
        if let Some((old, used)) = self.entries.remove(&key) {
            self.retained -= cost(&key, &old);
            self.order.remove(&used);
        }
        if self.max_bytes == 0 || bytes > self.max_bytes { return; }
        self.tick += 1;
        self.order.insert(self.tick, key.clone());
        self.entries.insert(key, (value, self.tick));
        self.retained += bytes;
        while self.retained > self.max_bytes {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some((old, _)) = self.entries.remove(&oldest) { self.retained -= cost(&oldest, &old); }
        }
    }
}

/// `translationCacheKey(db, from, target, reverse, text)`: the JSON array of what the request depends on, then the text.
pub(crate) fn key(settings: &Db, from: &[u16], target: &[u16], reverse: bool, text: &[u16], budget: &Budget) -> Result<Units, Error> {
    let mut output = utf16(if reverse { "[true," } else { "[false," });
    json_string(&settings.translator_type, &mut output, budget)?;
    output.push(u16::from(b','));
    json_string(&settings.input_language, &mut output, budget)?;
    output.push(u16::from(b','));
    json_string(from, &mut output, budget)?;
    output.push(u16::from(b','));
    json_string(target, &mut output, budget)?;
    output.push(u16::from(b','));
    match settings.deeplx_url.as_deref().filter(|_| settings.translator_type == utf16("deeplX")) {
        Some(url) => json_string(url, &mut output, budget)?,
        None => output.extend(utf16("null")),
    }
    output.extend(utf16(if settings.experimental_google { ",true]" } else { ",false]" }));
    budget.work(text.len() + 1)?;
    output.extend_from_slice(text);
    Ok(output)
}

/// `rememberTranslation`: an existing entry is kept.
pub(crate) fn remember(cache: &mut dyn TranslationCache, key: Units, value: Units) {
    if cache.get(&key).is_none() { cache.set(key, value); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_recently_used_entries_leave_first() {
        // Each entry costs (1 + 1) * 2 + 32 = 36 bytes.
        let mut cache = ByteBudgetCache::new(72);
        cache.set(utf16("a"), utf16("1"));
        cache.set(utf16("b"), utf16("2"));
        assert_eq!(cache.get(&utf16("a")), Some(utf16("1")));
        cache.set(utf16("c"), utf16("3"));
        assert_eq!(cache.get(&utf16("b")), None);
        assert_eq!(cache.get(&utf16("a")), Some(utf16("1")));
        assert_eq!(cache.get(&utf16("c")), Some(utf16("3")));
        // An entry larger than the whole budget is not kept, and a replaced key drops its old value.
        cache.set(utf16("a"), vec![0x61; 40]);
        assert_eq!(cache.get(&utf16("a")), None);
        assert_eq!(cache.get(&utf16("c")), Some(utf16("3")));
    }
}
