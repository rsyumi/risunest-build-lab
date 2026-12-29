//! What a plan searches with: a program that finds a match, and one that reads the groups of a match that was found.
//!
//! The crate's own `Regex` keeps the memory of its searches for every processor and picks one by the thread. The app draws
//! each message on a thread of its own, so all of them would fill one after another, each with room for every group in every
//! state. Here a pattern keeps the memory of one search, without groups.

use regex_automata::meta::{self, Cache};
use regex_automata::nfa::thompson::backtrack::{self, BoundedBacktracker};
use regex_automata::nfa::thompson::{self, pikevm::PikeVM, WhichCaptures};
use regex_automata::util::primitives::NonMaxUsize;
use regex_automata::{Anchored, Input};
use std::ops::Range;
use std::sync::{Mutex, PoisonError};

const PROGRAM_BYTES: usize = 4 << 20;
/// The states that one direction of a search writes down, with [`STATE_BYTES_PER_COST`] more for each of the pattern's own.
/// Past it the crate starts them anew, and with room for a few states only it would search without them, at a hundredth of
/// the speed.
const STATE_BYTES: usize = 1 << 18;
const STATE_BYTES_PER_COST: usize = 64;
/// What a search may leave to the next one, by the cost of the pattern. Card rules on long messages stay below it. The cost of
/// a long list of words grows with its letters, and its states do not.
const LEFT_BYTES: usize = 32 << 10;
const LEFT_BYTES_PER_COST: usize = 640;
const MAX_LEFT_BYTES: usize = 1 << 19;
/// One bit for each state at each byte of a match. A longer match is read faster by the general engine.
const VISITED_BYTES: usize = 1 << 16;

/// An estimate of the heap that both programs of a pattern hold once they have searched.
pub(super) fn heap_bytes(cost: usize) -> usize { (8 << 10) + 128 * cost + left_bytes(cost) }

fn left_bytes(cost: usize) -> usize { (LEFT_BYTES + LEFT_BYTES_PER_COST * cost).min(MAX_LEFT_BYTES) }

#[derive(Debug)]
pub(super) struct Finder { regex: meta::Regex, cost: usize, left: Mutex<Option<Box<Cache>>> }

impl Finder {
    /// `None` for a program of more than [`PROGRAM_BYTES`].
    pub(super) fn new(source: &str, cost: usize) -> Option<Self> {
        // Another crate of a build can turn on the features of the whole and of the one-pass DFAs, which gain nothing here.
        let config = meta::Config::new().which_captures(WhichCaptures::Implicit).onepass(false).dfa(false)
            .nfa_size_limit(Some(PROGRAM_BYTES)).hybrid_cache_capacity(STATE_BYTES + STATE_BYTES_PER_COST * cost).pool_capacity(1);
        Some(Self { regex: meta::Builder::new().configure(config).build(source).ok()?, cost, left: Mutex::default() })
    }

    /// With the memory that the last search left. A search beside another one does not wait for it and makes its own.
    pub(super) fn search(&self) -> Search<'_> {
        let left = self.left.lock().unwrap_or_else(PoisonError::into_inner).take();
        Search { finder: self, cache: Some(left.unwrap_or_else(|| Box::new(self.regex.create_cache()))) }
    }
}

/// One search or several in a row.
pub(super) struct Search<'a> { finder: &'a Finder, cache: Option<Box<Cache>> }

impl Search<'_> {
    /// The first match that begins at `start` or behind it.
    pub(super) fn find(&mut self, input: &str, start: usize) -> Option<Range<usize>> {
        self.finder.regex.search_with(self.cache.as_mut()?, &Input::new(input).span(start..input.len())).map(|found| found.range())
    }
}

impl Drop for Search<'_> {
    fn drop(&mut self) {
        let left = self.cache.take_if(|cache| cache.memory_usage() <= left_bytes(self.finder.cost));
        *self.finder.left.lock().unwrap_or_else(PoisonError::into_inner) = left;
    }
}

#[derive(Debug)]
pub(super) struct Reader(BoundedBacktracker);

impl Reader {
    pub(super) fn new(source: &str) -> Option<Self> {
        BoundedBacktracker::builder().configure(backtrack::Config::new().visited_capacity(VISITED_BYTES))
            .thompson(thompson::Config::new().nfa_size_limit(Some(PROGRAM_BYTES))).build(source).ok().map(Self)
    }

    pub(super) fn read(&self) -> Read<'_> {
        Read { reader: &self.0, cache: self.0.create_cache(), slots: vec![None; self.0.get_nfa().group_info().slot_len()] }
    }
}

/// The groups of the match that was read last.
pub(super) struct Read<'a> { reader: &'a BoundedBacktracker, cache: backtrack::Cache, slots: Vec<Option<NonMaxUsize>> }

impl Read<'_> {
    /// Reads the match that a search found at `whole`, `false` when that is too long for [`VISITED_BYTES`].
    pub(super) fn short(&mut self, input: &str, whole: Range<usize>) -> bool {
        self.reader.try_search_slots(&mut self.cache, &Input::new(input).span(whole).anchored(Anchored::Yes), &mut self.slots)
            .is_ok_and(|found| found.is_some())
    }

    /// Reads a match of any length, in a time that grows with the number of [`Self::slots`] as well.
    pub(super) fn long(&mut self, input: &str, whole: Range<usize>) -> Option<()> {
        let machine = PikeVM::new_from_nfa(self.reader.get_nfa().clone()).ok()?;
        machine.search_slots(&mut machine.create_cache(), &Input::new(input).span(whole).anchored(Anchored::Yes), &mut self.slots).map(drop)
    }

    /// Two for each group, the whole match included.
    pub(super) fn slots(&self) -> usize { self.slots.len() }

    pub(super) fn group(&self, group: usize) -> Option<Range<usize>> {
        let slot = |index: usize| self.slots.get(index).copied().flatten().map(NonMaxUsize::get);
        Some(slot(2 * group)?..slot(2 * group + 1)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{tests::budget, CompiledPattern};
    use risunest_ir::Text;

    #[test]
    fn a_pattern_keeps_the_memory_of_one_search_within_the_estimate() {
        let mut state = 1u32;
        let text: String = (0..20_000).map(|_| { state = state.wrapping_mul(48_271) % 0x7fff_ffff; if state & 64 == 0 { 'a' } else { 'b' } }).collect();
        let kept = |source: &str, cost: usize, text: &str| {
            let finder = Finder::new(source, cost).unwrap();
            std::thread::scope(|scope| for _ in 0..8 { scope.spawn(|| {
                // Neither of two searches at once waits for the other.
                let (mut one, mut two) = (finder.search(), finder.search());
                assert_eq!((one.find(text, 0), two.find(text, 0)), (None, None));
            }); });
            let left = finder.left.lock().unwrap();
            left.as_ref().map(|cache| finder.regex.memory_usage() + cache.memory_usage())
        };
        assert!(kept("b[^b]+c", 13, &text).is_some_and(|bytes| bytes <= heap_bytes(13)));
        // The states of these take more than a pattern of their cost and than any pattern may leave.
        assert_eq!((kept("a[ab]{100}c", 210, &text), kept("a[ab]{2000}c", 4010, &text[..4_000])), (None, None));
    }

    #[test]
    fn the_size_of_a_long_list_of_words_is_near_what_its_plan_holds() {
        let words = (0..900).map(|word| format!("낱말{word}번")).collect::<Vec<_>>().join("|");
        let compile = || CompiledPattern::compile(&format!("<a:({words})>").encode_utf16().collect::<Vec<_>>(), "g").unwrap();
        let (compiled, input) = (compile(), Text::from_str("<a:낱말7번>", &budget()).unwrap());
        let (plan, view) = compiled.safe_for(&input).unwrap();
        assert!(plan.find_from(view, 0).unwrap().is_some());
        let (finder, reader) = (plan.finder.get().unwrap().as_ref().unwrap(), plan.reader.get().unwrap().as_ref().unwrap());
        let held = finder.regex.memory_usage() + finder.left.lock().unwrap().as_ref().unwrap().memory_usage() + reader.0.get_nfa().memory_usage();
        let counted = compiled.compiled_bytes() - compile().without_plan().compiled_bytes();
        assert!((held..8 * held).contains(&counted), "{counted} for {held}");
    }
}
