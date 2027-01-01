//! HypaV2 summary memory (`src/ts/process/memory/hypav2.ts:334-668`) over a captured stored record and injected
//! tokenizer, retrieval and summary services. A failed summary batch is skipped and the scan continues after it, and
//! three consecutive failures end the run with an error, as upstream RisuAI does.
mod data;
pub(crate) mod key;

use crate::hanurai::{Retrieval, RetrievalOutput, ScoredDocument};
use data::{memo_value, raw_memo, Memory};
use key::{unique, Key, KeyIndex};
use crate::record::ended;
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::num::number_to_text;
use risunest_ir::ordering::sort_descending;
use risunest_ir::stage::{Effect, HostReply, HostRequest, MemoryInput, MemoryOutput, MemoryStage, StageError, Step, TokenCounter, TokenInput};
use risunest_ir::text::is_whitespace;
use risunest_ir::{Budget, Charge, OwnedVec, Text, Value};
use std::borrow::Cow;
use std::mem::size_of;

/// Settings captured once before an invocation, after settings normalization. Values keep JavaScript number
/// arithmetic; nothing is rounded or clamped.
pub struct HypaV2Config {
    /// `maxResponse`.
    pub max_response: f64,
    /// `hypaAllocatedTokens`.
    pub allocated_tokens: f64,
    /// `hypaChunkSize`.
    pub chunk_size: f64,
}

/// What the summary helper returned (`summary`, `hypav2.ts:38-143`).
pub enum SummaryOutput {
    Success(Text),
    /// `success: false` with its message, such as a caught summarizer rejection.
    Failed(Text),
}

/// Summarizes one batch text with the mode, prompt and model the service was built with. A returned
/// [`SummaryOutput::Failed`] skips the batch; an `Err` is a terminal dependency failure, cancellation or limit.
pub trait SummaryService {
    fn summarize(&mut self, input: Text, budget: &Budget) -> Result<Step<SummaryOutput>, StageError>;
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<SummaryOutput>, StageError>;
    /// Whether [`Self::summarize_all`] can hand several inputs to the host at once.
    fn runs_together(&self) -> bool { false }
    /// Starts a summary of every input and waits for the first. [`Self::following`] waits for each later one.
    fn summarize_all(&mut self, _inputs: Vec<Text>, _budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        Err(invalid("summary-batch"))
    }
    /// Like summarize_all, but renders each request into a bounded writer before yielding the batch.
    fn summarize_staged(&mut self, _inputs: &mut dyn Iterator<Item = Result<Text, StageError>>,
        _writer: Box<dyn risunest_ir::history::PreparedBatchWriter>, _budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        Err(invalid("summary-batch"))
    }
    fn following(&mut self) -> Result<Step<SummaryOutput>, StageError> { Err(invalid("summary-batch")) }
}

const DOCUMENT_PREFIX: &str = "search_document: ";
/// `searchDocumentPrefix.length`: ranked documents lose this many UTF-16 units without a prefix check.
const DOCUMENT_PREFIX_UNITS: usize = 17;
const MAX_SUMMARY_FAILURES: u32 = 3;
const MEMORY_FIELD: &str = "hypaV2Data";

/// One HypaV2 invocation. A completed or failed instance cannot run again: dependencies may already have done work.
pub struct HypaV2<T, R, S> {
    config: HypaV2Config,
    stored: Option<Value>,
    tokenizer: T,
    retrieval: R,
    summary: S,
    started: bool,
    suspended: Option<(Box<State>, Dependency)>,
}

#[derive(Clone, Copy)]
enum Dependency { Tokenizer, Summary, Retrieval }

enum Reply { Count(u32), Summary(SummaryOutput), Retrieval(RetrievalOutput) }

enum Phase {
    /// Deducts the already summarized prefix `next..end`.
    Prefix { next: usize, end: usize },
    Loop,
    /// Collects a batch; `closed` once a candidate would exceed the chunk size.
    Scan { closed: bool },
    Recount,
    Summary,
    SummaryCount,
    Main,
    Prepare,
    Query,
    Detail,
    Wrapper,
}

struct AggregatedScore { document: Text, score: f64 }

struct State {
    chats: Vec<PromptMessage>,
    raw_memos: OwnedVec<(usize, Value)>,
    memory: Memory,
    tokens: f64,
    max_context: f64,
    idx: usize,
    failures: u32,
    batch: OwnedVec<usize>,
    batch_tokens: f64,
    /// A summary of this run is in `memory`, so every outcome stores it.
    has_new_summary: bool,
    /// The message being counted when the count must outlive a yield or becomes part of the result.
    candidate: Option<PromptMessage>,
    main_index: usize,
    main_prompt: Text,
    main_tokens: f64,
    distance: usize,
    scores: OwnedVec<Option<AggregatedScore>>,
    score_index: KeyIndex,
    ranked: OwnedVec<Option<Text>>,
    rank_index: usize,
    detail_prompt: Text,
    detail_tokens: f64,
    phase: Phase,
}

enum Call { Count(usize), Candidate, Summarize(Text), Prepare(Vec<Text>, Charge), Query(Text) }
enum Finish { Error(Text), Complete }
enum Next { Call(Call), Finish(Finish) }
/// How far one dependency took the run.
enum Turn { Next, Wait(Dependency, HostRequest), Finish(Finish) }

fn text(value: &str, budget: &Budget) -> Result<Text, StageError> { Ok(Text::from_str(value, budget)?) }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }
fn system(content: Text) -> PromptMessage { PromptMessage::new(Role::System, content) }

fn lift<T>(step: Step<T>, reply: fn(T) -> Reply) -> Step<Reply> {
    match step { Step::NeedsHost(request) => Step::NeedsHost(request), Step::Done(value) => Step::Done(reply(value)) }
}

fn concat(parts: &[&Text], budget: &Budget) -> Result<Text, StageError> {
    let mut result = text("", budget)?;
    for part in parts { result.append(part)?; }
    Ok(result)
}

fn whitespace_only(content: &Text, budget: &Budget) -> Result<bool, StageError> {
    budget.work(content.len_units())?;
    for (index, unit) in content.units().enumerate() {
        if index & 4095 == 0 { budget.check()?; }
        if !is_whitespace(unit) { return Ok(false); }
    }
    Ok(true)
}

fn memo_key(text: Option<&Text>, raw: Option<&Value>, budget: &Budget) -> Result<Option<Key>, StageError> {
    match raw { Some(value) => Key::of(value, budget), None => Ok(Some(Key::memo(text, budget)?)) }
}

fn same_memo(left: (&Option<Text>, Option<&Value>), right: (&Option<Text>, Option<&Value>), budget: &Budget)
    -> Result<bool, StageError> {
    let ((left, left_raw), (right, right_raw)) = (left, right);
    if left_raw.is_some() || right_raw.is_some() {
        let left = memo_key(left.as_ref(), left_raw, budget)?;
        let right = memo_key(right.as_ref(), right_raw, budget)?;
        return Ok(left.is_some() && left == right);
    }
    budget.work(1)?;
    Ok(match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => { budget.work(left.len_units().min(right.len_units()))?; left.equals(right) }
        _ => false,
    })
}

/// A JS canonical array index, which `Object.entries` lists before every other key.
fn array_index(units: &[u16]) -> Option<u32> {
    if units.is_empty() || units.len() > 10 { return None; }
    if units[0] == 48 { return (units.len() == 1).then_some(0); }
    let mut value: u32 = 0;
    for &unit in units {
        if !(48..=57).contains(&unit) { return None; }
        value = value.checked_mul(10)?.checked_add(u32::from(unit - 48))?;
    }
    (value < u32::MAX).then_some(value)
}

/// `split("\n\n").map(trim).filter(nonempty)` (`:538-541`).
fn summary_details(summary: &Text, budget: &Budget) -> Result<OwnedVec<Option<Text>>, StageError> {
    budget.work(summary.len_units())?;
    let mut units = OwnedVec::new(budget)?;
    for (index, unit) in summary.units().enumerate() {
        if index & 4095 == 0 { budget.check()?; }
        units.push(unit)?;
    }
    let units = units.as_slice();
    let mut details = OwnedVec::new(budget)?;
    let push = |start: usize, end: usize, details: &mut OwnedVec<Option<Text>>| -> Result<(), StageError> {
        let piece = summary.slice(start, end, budget)?.trim(budget)?;
        if piece.len_units() != 0 { details.push(Some(piece))?; }
        Ok(())
    };
    let (mut start, mut at) = (0, 0);
    while at + 1 < units.len() {
        if units[at] == 10 && units[at + 1] == 10 {
            push(start, at, &mut details)?;
            at += 2;
            start = at;
        } else { at += 1; }
    }
    push(start, units.len(), &mut details)?;
    Ok(details)
}

impl<T: TokenCounter + Send, R: Retrieval + Send, S: SummaryService + Send> HypaV2<T, R, S> {
    /// `stored` is the room's `hypaV2Data` as captured, `None` when absent.
    pub fn new(config: HypaV2Config, stored: Option<Value>, tokenizer: T, retrieval: R, summary: S) -> Self {
        Self { config, stored, tokenizer, retrieval, summary, started: false, suspended: None }
    }

    /// What the waiting run stores if it goes no further, once it made a summary.
    pub fn paid(&self, budget: &Budget) -> Result<Option<Vec<Effect>>, StageError> {
        let Some((state, _)) = self.suspended.as_ref().filter(|(state, _)| state.has_new_summary) else { return Ok(None) };
        let value = state.memory.copy(budget)?.encode(budget)?;
        Ok(Some(vec![Effect::ChatField { field: text(MEMORY_FIELD, budget)?, value }]))
    }

    fn admit(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Value)>, budget: &Budget) -> Result<Box<State>, StageError> {
        budget.check()?;
        let mut memos = KeyIndex::new();
        for (position, chat) in input.chats.iter().enumerate() {
            if let Some(key) = memo_key(chat.memo.as_ref(), raw_memo(raw_memos.as_slice(), position), budget)? {
                memos.first(key, position, budget)?;
            }
        }
        let mut memory = Memory::decode(self.stored.take(), &input.chats, raw_memos.as_slice(), &memos, budget)?;
        memory.clean(&memos, budget)?;
        // Continue after the first chat whose memo is the final surviving main's lastChatMemo (`:380-395`).
        let resumed = match memory.last_chat_memo(budget)? { Some(key) => memos.get(&key, budget)?.map(|position| position + 1), None => None };
        drop(memos);
        let tokens = input.current_tokens - self.config.max_response + self.config.allocated_tokens;
        let end = resumed.unwrap_or(0);
        Ok(Box::new(State {
            chats: input.chats, raw_memos, memory, tokens, max_context: input.max_context_tokens, idx: end, failures: 0,
            batch: OwnedVec::new(budget)?, batch_tokens: 0.0, has_new_summary: false, candidate: None,
            main_index: 0, main_prompt: text("", budget)?, main_tokens: 0.0,
            distance: 1, scores: OwnedVec::new(budget)?, score_index: KeyIndex::new(), ranked: OwnedVec::new(budget)?, rank_index: 0,
            detail_prompt: text("", budget)?, detail_tokens: 0.0,
            phase: Phase::Prefix { next: 0, end },
        }))
    }

    fn next(&self, state: &mut State, budget: &Budget) -> Result<Next, StageError> {
        loop {
            budget.work(1)?;
            let length = state.chats.len();
            match &mut state.phase {
                Phase::Prefix { next, end } => {
                    if *next < *end { return Ok(Next::Call(Call::Count(*next))); }
                    state.phase = Phase::Loop;
                }
                Phase::Loop => {
                    if state.tokens > state.max_context {
                        state.batch = OwnedVec::new(budget)?;
                        state.batch_tokens = 0.0;
                        state.phase = Phase::Scan { closed: false };
                    } else { state.phase = Phase::Main; }
                }
                Phase::Scan { closed } => {
                    // The last four messages are never summarized (`:414-417`).
                    if !*closed && state.batch_tokens < self.config.chunk_size && state.idx + 4 < length {
                        return Ok(Next::Call(Call::Count(state.idx)));
                    }
                    if state.batch.as_slice().is_empty() {
                        if state.idx + 4 >= length {
                            let tokens = number_to_text(state.tokens, budget)?;
                            let error = concat(&[&text("[HypaV2] Input tokens (", budget)?, &tokens, &text(") exceeds max context size (", budget)?,
                                &number_to_text(state.max_context, budget)?,
                                &text("), but can't summarize last 4 messages. Please increase max context size to at least ", budget)?,
                                &tokens, &text(".", budget)?], budget)?;
                            return Ok(Next::Finish(Finish::Error(error)));
                        }
                        state.phase = Phase::Recount;
                        return Ok(Next::Call(Call::Count(state.idx)));
                    }
                    let mut input = text("", budget)?;
                    let separator = text(": ", budget)?;
                    let newline = text("\n", budget)?;
                    for (index, &position) in state.batch.as_slice().iter().enumerate() {
                        budget.work(1)?;
                        if index != 0 { input.append(&newline)?; }
                        let chat = &state.chats[position];
                        input.append(&text(chat.role.name(), budget)?)?;
                        input.append(&separator)?;
                        input.append(&chat.content)?;
                    }
                    state.phase = Phase::Summary;
                    return Ok(Next::Call(Call::Summarize(input)));
                }
                Phase::SummaryCount => return Ok(Next::Call(Call::Candidate)),
                Phase::Recount | Phase::Summary | Phase::Wrapper => return Err(invalid("hypa-v2-phase")),
                Phase::Main => {
                    if state.main_index < state.memory.mains.as_slice().len() {
                        let content = state.memory.main_text(state.main_index, budget)?.copy(budget)?;
                        state.candidate = Some(system(content));
                        return Ok(Next::Call(Call::Candidate));
                    }
                    state.phase = Phase::Prepare;
                }
                Phase::Prepare => {
                    let mut documents = OwnedVec::new(budget)?;
                    let prefix = text(DOCUMENT_PREFIX, budget)?;
                    for index in 0..state.memory.details.as_slice().len() {
                        let trimmed = state.memory.detail_text(index, budget)?.trim(budget)?;
                        if trimmed.len_units() != 0 { documents.push(Some(concat(&[&prefix, &trimmed], budget)?))?; }
                    }
                    // The outer Vec is charged while this policy owns it; the retrieval dependency owns it afterwards.
                    let count = documents.as_slice().len();
                    let charge = budget.reserve_owned(count.checked_mul(size_of::<Text>()).ok_or_else(|| StageError::Limit(Cow::Borrowed("owned-bytes")))?)?;
                    let mut list = Vec::new();
                    list.try_reserve_exact(count).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
                    for document in documents.as_mut_slice() { list.push(document.take().expect("each document moves once")); }
                    return Ok(Next::Call(Call::Prepare(list, charge)));
                }
                Phase::Query => {
                    // The original last three chats, newest first, including empty content (`:589-599`).
                    if state.distance <= 3 && state.distance <= length {
                        let query = concat(&[&text("search_query: ", budget)?, &state.chats[length - state.distance].content], budget)?;
                        return Ok(Next::Call(Call::Query(query)));
                    }
                    Self::rank(state, budget)?;
                    state.phase = Phase::Detail;
                }
                Phase::Detail => {
                    let remaining = self.config.allocated_tokens - state.main_tokens - state.detail_tokens;
                    if remaining > 0.0 && state.rank_index < state.ranked.as_slice().len() {
                        let ranked = state.ranked.as_mut_slice()[state.rank_index].take().expect("ranked detail");
                        state.rank_index += 1;
                        let content = ranked.slice(DOCUMENT_PREFIX_UNITS, ranked.len_units(), budget)?;
                        state.candidate = Some(system(content));
                        return Ok(Next::Call(Call::Candidate));
                    }
                    let content = concat(&[&text("<Past Events Summary>", budget)?, &state.main_prompt,
                        &text("</Past Events Summary>\n<Past Events Details>", budget)?, &state.detail_prompt,
                        &text("</Past Events Details>", budget)?], budget)?;
                    state.candidate = Some(system(content));
                    state.phase = Phase::Wrapper;
                    return Ok(Next::Call(Call::Candidate));
                }
            }
        }
    }

    /// `Object.entries(scoredResults).sort((a, b) => b[1] - a[1])`: index-like keys first, then first-seen order.
    fn rank(state: &mut State, budget: &Budget) -> Result<(), StageError> {
        let count = state.scores.as_slice().len();
        let mut indexed = OwnedVec::new(budget)?;
        let mut order = OwnedVec::new(budget)?;
        for (position, entry) in state.scores.as_slice().iter().enumerate() {
            let document = &entry.as_ref().expect("aggregated score").document;
            budget.work(document.len_units().min(10).saturating_add(1))?;
            let mut units = [0u16; 10];
            let length = document.len_units();
            let index = if length <= 10 {
                for (slot, unit) in units.iter_mut().zip(document.units()) { *slot = unit; }
                array_index(&units[..length])
            } else { None };
            match index { Some(index) => indexed.push((index, position))?, None => order.push(position)? }
        }
        if !indexed.as_slice().is_empty() {
            budget.work(indexed.as_slice().len().saturating_mul(usize::BITS as usize))?;
            indexed.as_mut_slice().sort_unstable_by_key(|(index, _)| *index);
            let mut all = OwnedVec::new(budget)?;
            for (_, position) in indexed.as_slice() { all.push(*position)?; }
            for position in order.as_slice() { all.push(*position)?; }
            order = all;
        }
        debug_assert_eq!(order.as_slice().len(), count);
        let scores = &state.scores;
        sort_descending(order.as_mut_slice(), &|position| scores.as_slice()[position].as_ref().expect("aggregated score").score, budget)?;
        state.score_index = KeyIndex::new();
        state.ranked = OwnedVec::new(budget)?;
        for &position in order.as_slice() {
            budget.work(1)?;
            let document = state.scores.as_mut_slice()[position].take().expect("each score ranks once").document;
            state.ranked.push(Some(document))?;
        }
        state.scores = OwnedVec::new(budget)?;
        Ok(())
    }

    fn aggregate(state: &mut State, results: Vec<ScoredDocument>, budget: &Budget) -> Result<(), StageError> {
        let distance = state.distance as f64;
        for result in results {
            let document = match result.document { Some(document) => document, None => text("undefined", budget)? };
            // Assigning a number to `__proto__` is ignored by the object.
            if document.equals_ascii(b"__proto__") { continue; }
            let weighted = result.score / distance;
            let key = Key::text(&document, budget)?;
            match state.score_index.get(&key, budget)? {
                Some(position) => {
                    let previous = &mut state.scores.as_mut_slice()[position].as_mut().expect("aggregated score").score;
                    // `(previous || 0) + score`: a zero or NaN total restarts from zero.
                    let base = if *previous != 0.0 && !previous.is_nan() { *previous } else { 0.0 };
                    *previous = base + weighted;
                }
                None => {
                    let position = state.scores.as_slice().len();
                    state.score_index.first(key, position, budget)?;
                    state.scores.push(Some(AggregatedScore { document, score: 0.0 + weighted }))?;
                }
            }
        }
        state.distance += 1;
        Ok(())
    }

    fn accept(&self, state: &mut State, reply: Reply, budget: &Budget) -> Result<Option<Finish>, StageError> {
        budget.check()?;
        match (std::mem::replace(&mut state.phase, Phase::Loop), reply) {
            (Phase::Prefix { next, end }, Reply::Count(count)) => {
                state.tokens -= f64::from(count);
                state.phase = Phase::Prefix { next: next + 1, end };
            }
            (Phase::Scan { .. }, Reply::Count(count)) => {
                let count = f64::from(count);
                let chat = &state.chats[state.idx];
                // Index zero and whitespace-only content are counted, then skipped without a deduction.
                let closed = if state.idx == 0 || whitespace_only(&chat.content, budget)? { state.idx += 1; false }
                else if state.batch_tokens + count > self.config.chunk_size { true }
                else {
                    state.batch.push(state.idx)?;
                    state.batch_tokens += count;
                    state.idx += 1;
                    false
                };
                state.phase = Phase::Scan { closed };
            }
            (Phase::Recount, Reply::Count(count)) => {
                let count = number_to_text(f64::from(count), budget)?;
                let error = concat(&[&text("[HypaV2] Message tokens (", budget)?, &count, &text(") exceeds chunk size (", budget)?,
                    &number_to_text(self.config.chunk_size, budget)?, &text("). Please increase chunk size to at least ", budget)?,
                    &count, &text(".", budget)?], budget)?;
                return Ok(Some(Finish::Error(error)));
            }
            (Phase::Summary, Reply::Summary(SummaryOutput::Failed(_))) => {
                // The failed batch stays skipped: idx has already advanced past it (`:495-508`).
                state.failures += 1;
                if state.failures >= MAX_SUMMARY_FAILURES {
                    return Ok(Some(Finish::Error(text("[HypaV2] Summarization failed multiple times. Aborting to prevent infinite loop.", budget)?)));
                }
            }
            (Phase::Summary, Reply::Summary(SummaryOutput::Success(summary))) => {
                state.failures = 0;
                state.candidate = Some(system(summary.copy(budget)?));
                state.phase = Phase::SummaryCount;
                let details = summary_details(&summary, budget)?;
                let mut memos = OwnedVec::new(budget)?;
                let raw = state.raw_memos.as_slice();
                for &position in state.batch.as_slice() {
                    memos.push(memo_value(&state.chats[position], raw_memo(raw, position), budget)?)?;
                }
                let last = *state.batch.as_slice().last().ok_or_else(|| invalid("hypa-v2-batch"))?;
                let last = memo_value(&state.chats[last], raw_memo(raw, last), budget)?;
                let memos = unique(memos.as_mut_slice(), budget)?;
                state.memory.append(summary, memos, last, details, budget)?;
                state.has_new_summary = true;
                state.tokens -= state.batch_tokens;
            }
            // The summary count is observable but never added to the total (`:512-515`).
            (Phase::SummaryCount, Reply::Count(_)) => { state.candidate = None; }
            (Phase::Main, Reply::Count(count)) => {
                let count = f64::from(count);
                let candidate = state.candidate.take().ok_or_else(|| invalid("hypa-v2-main"))?;
                // The first main summary over half the allocation ends the section (`:564-572`).
                if state.main_tokens + count > self.config.allocated_tokens / 2.0 { state.phase = Phase::Prepare; }
                else {
                    state.main_prompt.append(&text("\n\n", budget)?)?;
                    state.main_prompt.append(&candidate.content)?;
                    state.main_tokens += count;
                    state.main_index += 1;
                    state.phase = Phase::Main;
                }
            }
            (Phase::Prepare, Reply::Retrieval(RetrievalOutput::Prepared)) => { state.phase = Phase::Query; }
            (Phase::Query, Reply::Retrieval(RetrievalOutput::Scored(results))) => {
                Self::aggregate(state, results, budget)?;
                state.phase = Phase::Query;
            }
            (Phase::Detail, Reply::Count(count)) => {
                let count = f64::from(count);
                let candidate = state.candidate.take().ok_or_else(|| invalid("hypa-v2-detail"))?;
                // The first detail over the remaining allocation ends the section (`:606-623`).
                if count > self.config.allocated_tokens - state.main_tokens - state.detail_tokens {
                    state.ranked = OwnedVec::new(budget)?;
                    state.rank_index = 0;
                } else {
                    state.detail_prompt.append(&candidate.content)?;
                    state.detail_prompt.append(&text("\n\n", budget)?)?;
                    state.detail_tokens += count;
                }
                state.phase = Phase::Detail;
            }
            (Phase::Wrapper, Reply::Count(count)) => {
                state.tokens += f64::from(count);
                return Ok(Some(Finish::Complete));
            }
            _ => return Err(invalid("hypa-v2-dependency-output")),
        }
        Ok(None)
    }

    /// Ends a run that cannot continue. It keeps the summaries the run made.
    fn stopped(&self, state: Box<State>, error: StageError, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        if !state.has_new_summary || budget.check().is_err() { return Err(error); }
        let message = ended("[HypaV2] ", &error, budget)?;
        self.finish(state, Finish::Error(message), budget).map_err(|_| error)
    }

    fn finish(&self, state: Box<State>, finish: Finish, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        budget.check()?;
        let State { chats, raw_memos, memory, tokens, idx, candidate, has_new_summary, .. } = *state;
        if let Finish::Error(error) = finish {
            // Errors return the original chats. The stored memory changes only by the summaries made before.
            let effects = if has_new_summary { vec![Effect::ChatField { field: text(MEMORY_FIELD, budget)?, value: memory.encode(budget)? }] }
                else { Vec::new() };
            return Ok(Step::Done(MemoryOutput { chats, current_tokens: tokens, effects, error: Some(error) }));
        }
        let mut message = candidate.ok_or_else(|| invalid("hypa-v2-wrapper"))?;
        message.memo = Some(text("supaMemory", budget)?);
        let length = chats.len();
        let limit = || StageError::Limit(Cow::Borrowed("owned-bytes"));
        let capacity = length.saturating_sub(idx).checked_add(3).ok_or_else(limit)?;
        // Outer containers are charged while this policy owns them; the returned output is outside the budget.
        let _charge = budget.reserve_owned(capacity.checked_mul(size_of::<PromptMessage>())
            .and_then(|n| n.checked_add(size_of::<Effect>())).ok_or_else(limit)?)?;
        let mut output = Vec::new();
        output.try_reserve_exact(capacity).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
        output.push(message);
        let mut held: [Option<(usize, PromptMessage)>; 2] = [None, None];
        for (position, chat) in chats.into_iter().enumerate() {
            budget.work(1)?;
            if position >= idx { output.push(chat); }
            else if position + 2 >= length { held[position + 2 - length] = Some((position, chat)); }
        }
        // Each of the original last two returns unless an output memo already equals its memo (`:642-647`).
        let retained = output.len();
        let mut appended = None;
        let raw = raw_memos.as_slice();
        for (position, chat) in held.into_iter().flatten() {
            let memo = (&chat.memo, raw_memo(raw, position));
            let mut present = false;
            for (offset, existing) in output.iter().enumerate() {
                let original = match offset {
                    0 => None,
                    offset if offset < retained => Some(idx + offset - 1),
                    _ => appended,
                };
                let existing = (&existing.memo, original.and_then(|position| raw_memo(raw, position)));
                if same_memo(existing, memo, budget)? { present = true; break; }
            }
            if !present { output.push(chat); appended = Some(position); }
        }
        let mut effects = Vec::new();
        effects.try_reserve_exact(1).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
        effects.push(Effect::ChatField { field: text(MEMORY_FIELD, budget)?, value: memory.encode(budget)? });
        Ok(Step::Done(MemoryOutput { chats: output, current_tokens: tokens - self.config.allocated_tokens, effects, error: None }))
    }

    fn drive(&mut self, mut state: Box<State>, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        loop {
            let turn = self.turn(&mut state, budget);
            state = match self.settle(state, turn, budget)? { Ok(state) => state, Err(step) => return Ok(step) };
        }
    }

    fn turn(&mut self, state: &mut State, budget: &Budget) -> Result<Turn, StageError> {
        let call = match self.next(state, budget)? {
            Next::Finish(finish) => return Ok(Turn::Finish(finish)),
            Next::Call(call) => call,
        };
        budget.check()?;
        let (dependency, step) = match call {
            Call::Count(position) => (Dependency::Tokenizer,
                lift(self.tokenizer.count(TokenInput::Message(&state.chats[position]), budget)?, Reply::Count)),
            Call::Candidate => {
                let candidate = state.candidate.as_ref().ok_or_else(|| invalid("hypa-v2-candidate"))?;
                (Dependency::Tokenizer, lift(self.tokenizer.count(TokenInput::Message(candidate), budget)?, Reply::Count))
            }
            Call::Summarize(input) => (Dependency::Summary, lift(self.summary.summarize(input, budget)?, Reply::Summary)),
            Call::Prepare(documents, charge) => {
                let step = self.retrieval.prepare(documents, budget);
                drop(charge);
                (Dependency::Retrieval, lift(step?, Reply::Retrieval))
            }
            Call::Query(query) => (Dependency::Retrieval, lift(self.retrieval.query(query, budget)?, Reply::Retrieval)),
        };
        self.answered(state, dependency, step, budget)
    }

    fn answered(&self, state: &mut State, dependency: Dependency, step: Step<Reply>, budget: &Budget) -> Result<Turn, StageError> {
        Ok(match step {
            Step::NeedsHost(request) => Turn::Wait(dependency, request),
            Step::Done(reply) => self.accept(state, reply, budget)?.map_or(Turn::Next, Turn::Finish),
        })
    }

    fn settle(&mut self, state: Box<State>, turn: Result<Turn, StageError>, budget: &Budget)
        -> Result<Result<Box<State>, Step<MemoryOutput>>, StageError> {
        Ok(Err(match turn {
            Ok(Turn::Next) => return Ok(Ok(state)),
            Ok(Turn::Wait(dependency, request)) => {
                self.suspended = Some((state, dependency));
                Step::NeedsHost(request)
            }
            Ok(Turn::Finish(finish)) => self.finish(state, finish, budget)?,
            Err(error) => self.stopped(state, error, budget)?,
        }))
    }
}

impl<T: TokenCounter + Send, R: Retrieval + Send, S: SummaryService + Send> MemoryStage for HypaV2<T, R, S> {
    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.run_with_memos(input, OwnedVec::new(budget)?, budget)
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Value)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        if self.started { return Err(invalid("hypa-v2-already-started")); }
        self.started = true;
        let state = self.admit(input, raw_memos, budget)?;
        self.drive(state, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        let (mut state, dependency) = self.suspended.take().ok_or_else(|| invalid("hypa-v2-not-suspended"))?;
        budget.check()?;
        let step = match dependency {
            Dependency::Tokenizer => self.tokenizer.resume(reply, budget).map(|step| lift(step, Reply::Count)),
            Dependency::Summary => self.summary.resume(reply, budget).map(|step| lift(step, Reply::Summary)),
            Dependency::Retrieval => self.retrieval.resume(reply, budget).map(|step| lift(step, Reply::Retrieval)),
        };
        let turn = step.and_then(|step| self.answered(&mut state, dependency, step, budget));
        match self.settle(state, turn, budget)? { Ok(state) => self.drive(state, budget), Err(step) => Ok(step) }
    }
}
