//! The searches that ran out of time while the app runs, as `RegexTimeoutMemory` of `src/ts/process/regexExecutor.ts`
//! keeps them: only the first send, display or button press waits for one.

use crate::runner::{OutputRule, Told, MAX_SKIPPED};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// The last texts that each rule keeps.
const MAX_TEXTS: usize = 4;
/// All rules with their texts.
const MAX_BYTES: usize = 2 << 20;

struct Stopped { rule: OutputRule, texts: Vec<StoppedText> }

struct StoppedText {
    units: Vec<u16>,
    /// The search began inside the text.
    later: bool,
    told: Told,
}

impl Stopped {
    fn bytes(&self) -> usize { 2 * (self.rule.units() + self.texts.iter().map(|text| text.units.len()).sum::<usize>()) }
}

/// Shared by every send, button press and display. The rule used last is at the end.
#[derive(Default)]
pub struct TimeoutMemory { rules: OnceLock<Mutex<Vec<Stopped>>> }

impl TimeoutMemory {
    /// `None` until a search ran out of time, which most libraries never see.
    fn rules(&self) -> Option<MutexGuard<'_, Vec<Stopped>>> {
        self.rules.get().map(|rules| rules.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn holds_rule(&self, find: impl Fn(&OutputRule) -> bool) -> bool {
        self.rules().is_some_and(|rules| rules.iter().any(|stopped| find(&stopped.rule)))
    }

    pub(crate) fn holds(&self, find: impl Fn(&OutputRule) -> bool, text: &[u16], later: bool) -> Option<Told> {
        let mut rules = self.rules()?;
        let index = rules.iter().position(|stopped| find(&stopped.rule))?;
        rules[index..].rotate_left(1);
        rules.last()?.texts.iter().find(|held| held.later == later && held.units == text).map(|held| held.told.clone())
    }

    pub(crate) fn remember(&self, rule: OutputRule, text: &[u16], later: bool) -> Told {
        let told = Told::default();
        if 2 * (rule.units() + text.len()) > MAX_BYTES { return told; }
        let units = text.to_vec();
        let mut rules = self.rules.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner);
        let index = rules.iter().position(|stopped| stopped.rule == rule);
        let mut stopped = index.map_or_else(|| Stopped { rule, texts: Vec::new() }, |index| rules.remove(index));
        stopped.texts.retain(|held| held.later != later || held.units != units);
        stopped.texts.push(StoppedText { units, later, told: told.clone() });
        while stopped.texts.len() > MAX_TEXTS || stopped.bytes() > MAX_BYTES { stopped.texts.remove(0); }
        rules.push(stopped);
        while rules.len() > MAX_SKIPPED || rules.iter().map(Stopped::bytes).sum::<usize>() > MAX_BYTES { rules.remove(0); }
        told
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(value: &str) -> Vec<u16> { value.encode_utf16().collect() }
    fn remember(memory: &TimeoutMemory, pattern: &str, text: &[u16]) { memory.remember(OutputRule::pattern(&units(pattern), ""), text, false); }
    fn holds(memory: &TimeoutMemory, pattern: &str, text: &[u16]) -> bool { memory.holds(|rule| rule.is_pattern(&units(pattern), ""), text, false).is_some() }

    #[test]
    fn a_rule_keeps_its_last_four_texts() {
        let memory = TimeoutMemory::default();
        for text in ["a", "b", "c", "a", "d", "e"] { remember(&memory, "rule", &units(text)); }
        let held = ["a", "b", "c", "d", "e"].map(|text| holds(&memory, "rule", &units(text)));
        assert_eq!(held, [true, false, true, true, true]);
    }

    #[test]
    fn the_rule_that_was_left_out_least_recently_goes_first() {
        let memory = TimeoutMemory::default();
        let text = units("text");
        for index in 0..128 { remember(&memory, &format!("rule {index}"), &text); }
        assert!(holds(&memory, "rule 0", &text));
        remember(&memory, "one more", &text);
        assert!(!holds(&memory, "rule 1", &text));
        for rule in ["rule 0", "rule 2", "one more"] { assert!(holds(&memory, rule, &text), "{rule}"); }
    }

    #[test]
    fn long_texts_stay_within_the_size_of_the_memory() {
        let memory = TimeoutMemory::default();
        let long = |letter: u8, units: usize| vec![u16::from(letter); units];
        let third = |letter: u8| long(letter, 340_000);
        remember(&memory, "short", &units("text"));
        for letter in *b"abcd" { remember(&memory, "long", &third(letter)); }
        // The oldest text of the rule made room, and nothing else had to.
        assert_eq!(b"abcd".map(|letter| holds(&memory, "long", &third(letter))), [false, true, true, true]);
        assert!(holds(&memory, "short", &units("text")));
        remember(&memory, "other", &third(b'a'));
        assert!(!holds(&memory, "long", &third(b'd')) && holds(&memory, "short", &units("text")) && holds(&memory, "other", &third(b'a')));
        // A text that is too long by itself takes the place of nothing.
        remember(&memory, "huge", &long(b'a', 1 << 20));
        assert!(!holds(&memory, "huge", &long(b'a', 1 << 20)) && holds(&memory, "other", &third(b'a')));
    }
}
