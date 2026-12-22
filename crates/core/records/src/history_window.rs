//! The generation history window: whether a send reads only the newest messages of its conversation, and which ones.
//! Mirrors `admitHistoryWindow` (`src/ts/process/historyWindowGeneration.ts`) and `selectHistoryWindow`
//! (`src/ts/process/historyWindowSelection.ts`). Nothing here reads the store or tokenizes: the caller feeds the rows
//! and counts the text the selector asks it to count.

use crate::message::{Disabled, Message};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value};

/// How a send treats its history, the result of `admitHistoryWindow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryMode {
    /// `null`: the send reads the whole conversation.
    Complete,
    /// `'none'`: a token window, with no long-term memory over the older part.
    Window,
    /// `'hypaV3'`: a token window that HypaV3 summaries stand in for the older part of.
    HypaV3,
}

/// The inputs of `admitHistoryWindow`, as `getHistoryWindowMemoryMode` (`src/ts/process/index.svelte.ts`) passes them.
#[derive(Debug, Clone, Copy)]
pub struct WindowAdmission {
    /// `historyLimit === true`, the per-call flag of a chat-screen send.
    pub requested: bool,
    /// The device setting `generationHistoryLimitEnabled`.
    pub enabled: bool,
    /// `maxContext`.
    pub max_context: f64,
    /// `!!character.supaMemory`.
    pub supa_memory: bool,
    /// `supaModelType === 'none'`: true only for that string, so a missing value counts as a memory model.
    pub supa_model_none: bool,
    /// `!!hanuraiEnable`.
    pub hanurai_enable: bool,
    /// `!!hypav2`.
    pub hypav2: bool,
    /// `!!hypaV3`.
    pub hypa_v3: bool,
}

/// `admitHistoryWindow`: a window applies only when the send asks for it, the option is on and `maxContext` is above
/// 0. Without an active memory system it is a plain window; Hanurai, HypaV2 and SupaMemory keep the whole
/// conversation, and HypaV3 alone gives the HypaV3 window.
pub fn admit_history_window(input: &WindowAdmission) -> HistoryMode {
    if !input.requested || !input.enabled || !(input.max_context > 0.0) { return HistoryMode::Complete; }
    let memory_active = input.supa_memory
        && (!input.supa_model_none || input.hanurai_enable || input.hypav2 || input.hypa_v3);
    if !memory_active { return HistoryMode::Window; }
    if input.hanurai_enable || input.hypav2 || !input.hypa_v3 { return HistoryMode::Complete; }
    HistoryMode::HypaV3
}

/// The walk's token budget, `maxContext * generationHistoryLimitMultiplier` (`prepareGenerationHistoryWindow`).
pub fn token_budget(max_context: f64, multiplier: f64) -> f64 { max_context * multiplier }

/// Rows the TS walk reads per page (`DEFAULT_PAGE_SIZE`), counted back from the newest row.
pub const PAGE_SIZE: usize = 64;

/// How a stored row takes part in the walk: its `disabled` flag, and the text counted for it, which is `data` when
/// that is a string and the empty string (`None`) otherwise, as TS counts `typeof data === 'string' ? data : ''`. A
/// row that is not an object walks as an empty enabled message, as TS walks a primitive row.
pub fn walk_row<'a>(row: &'a Value, budget: &Budget) -> Result<(Disabled, Option<&'a Text>), StageError> {
    let Ok(message) = Message::new(row) else { return Ok((Disabled::No, None)) };
    let text = match message.fields().get("data", budget)? { Some(Value::Text(text)) => Some(text), _ => None };
    Ok((message.disabled(budget)?, text))
}

/// Whether [`Selector::push`] wants another row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step { Continue, Stop }

/// The window a walk selected: the rows `[start, total)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: usize,
    /// The walk ended on an `allBefore` marker, which the window includes as its first row.
    pub ended_at_all_before: bool,
    /// Enabled rows the token walk counted; the extension counts none.
    pub enabled: usize,
    /// The tokens of those rows.
    pub tokens: u64,
}

/// The sans-IO walk of `selectHistoryWindow`. The caller feeds rows from the newest to the oldest, the row at
/// [`Selector::next`] each time, and counts a row's text only when [`Selector::push`] calls its counter: TS counts no
/// disabled row, no marker and no row of the extension.
///
/// The walk skips rows whose `disabled` is `true`, stops at an `allBefore` marker (and keeps it), and stops once the
/// counted tokens reach the budget with at least `minimum_messages` enabled rows. [`Selector::extend_to`] then takes
/// the window back to an absolute index, unless the walk ended on a marker or meets one on the way.
#[derive(Debug, Clone)]
pub struct Selector {
    budget: f64,
    minimum: f64,
    extend_to: Option<usize>,
    start: usize,
    enabled: usize,
    tokens: u64,
    ended_at_all_before: bool,
    reached_budget: bool,
}

impl Selector {
    /// A walk over a conversation of `total` rows. `minimum_messages` is a JS number, compared as TS compares it.
    pub fn new(total: usize, token_budget: f64, minimum_messages: f64) -> Self {
        Self { budget: token_budget, minimum: minimum_messages, extend_to: None, start: total, enabled: 0, tokens: 0,
            ended_at_all_before: false, reached_budget: false }
    }

    /// `extendTo`: once the token walk stops, the window keeps reading back to this absolute index. It may be set
    /// before the walk or after it stops.
    pub fn extend_to(&mut self, index: usize) { self.extend_to = Some(index); }

    /// Ends the walk at the rows fed so far, for a caller that can hold no more. False while the extension still needs
    /// older rows.
    pub fn leave_older_rows(&mut self) -> bool {
        if self.extending() { return false; }
        self.reached_budget = true;
        true
    }

    fn walking(&self) -> bool { self.start > 0 && !self.reached_budget && !self.ended_at_all_before }

    fn extending(&self) -> bool { !self.ended_at_all_before && self.extend_to.is_some_and(|to| self.start > to) }

    /// The absolute index of the row the selector needs next, or `None` once the window is decided.
    pub fn next(&self) -> Option<usize> { (self.walking() || self.extending()).then(|| self.start - 1) }

    /// Feeds the row at [`Selector::next`]. `count` returns the tokens of the row's text (see [`walk_row`]); it runs
    /// only for an enabled row of the token walk, and its error is returned as is, with the selector unchanged.
    pub fn push<E>(&mut self, disabled: Disabled, count: impl FnOnce() -> Result<u64, E>) -> Result<Step, E> {
        debug_assert!(self.next().is_some(), "a row pushed after the window was decided");
        if self.walking() {
            match disabled {
                Disabled::AllBefore => self.ended_at_all_before = true,
                Disabled::Yes => {}
                Disabled::No => {
                    let tokens = count()?;
                    self.enabled += 1;
                    self.tokens = self.tokens.saturating_add(tokens);
                    self.reached_budget = self.tokens as f64 >= self.budget && self.enabled as f64 >= self.minimum;
                }
            }
            self.start -= 1;
        } else if self.extending() {
            self.start -= 1;
            if disabled == Disabled::AllBefore { self.ended_at_all_before = true; }
        }
        Ok(if self.next().is_some() { Step::Continue } else { Step::Stop })
    }

    /// The window as far as the walk got.
    pub fn finish(&self) -> Selection {
        let Self { start, ended_at_all_before, enabled, tokens, .. } = *self;
        Selection { start, ended_at_all_before, enabled, tokens }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn a_failed_count_leaves_the_walk_where_it_was() {
        let mut selector = Selector::new(3, 10.0, 1.0);
        assert_eq!(selector.push(Disabled::No, || Err::<u64, &str>("tokenizer-input-limit")), Err("tokenizer-input-limit"));
        assert_eq!(selector.next(), Some(2));
        assert_eq!(selector.finish(), Selection { start: 3, ended_at_all_before: false, enabled: 0, tokens: 0 });
    }

    #[test]
    fn a_row_that_is_not_an_object_walks_as_an_empty_message() {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 16,
            max_text_units: 1 << 16, max_values: 1 << 16, max_depth: 64, max_work: 1 << 20 },
            Arc::new(AtomicBool::new(false))).unwrap();
        for row in [Value::Null, Value::Number(1.0), Value::Bool(true)] {
            assert!(matches!(walk_row(&row, &budget), Ok((Disabled::No, None))), "{row:?}");
        }
    }
}
