//! HypaV3 summary memory, standard and experimental modes (`src/ts/process/memory/hypav3.ts`), over a stored record and
//! injected tokenizer, retrieval, summary and `Math.random` services. Returned errors that carry memory
//! publish it. Errors TS throws publish nothing, unless the run already made a summary: that summary is paid for, so
//! every later error keeps it.
mod data;
mod history;
mod text;
mod window;

pub use text::{local_model_summary, sub_model_summary};
pub use window::{EffectiveMemos, HistoryWindowMemos, HistoryWindowPlan};

use crate::hanurai::{Retrieval, RetrievalOutput, ScoredDocument};
use crate::hypa_v2::key::{unique, Key, KeyIndex};
use crate::hypa_v2::{SummaryOutput, SummaryService};
use crate::record::{ended, ABORTED};
use data::Memory;
use history::{Batch, Chats};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::history::PreparedHistory;
use risunest_ir::num::number_to_text;
use risunest_ir::ordering::sort_descending;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{Effect, HostReply, HostRequest, MemoryInput, MemoryOutput, MemoryStage, StageError, Step, TokenCounter, TokenInput};
use risunest_ir::{Budget, Charge, OwnedVec, Text, Value};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::sync::Arc;
use text::{sanitize, separator, split, whitespace_only};

/// The history the caller prepared (`HypaV3PreparedHistory`).
pub enum HypaV3PreparedHistory {
    /// A history window: orphan cleanup also counts the memos of the whole conversation, and its `greeting`, which has none.
    Window { effective_memos: Vec<Text>, greeting: bool },
    /// A summary-aware history that already starts after `boundary_memo`.
    Boundary { boundary_memo: Text, effective_memos: Vec<Text>, history_start_index: usize },
    /// Identical to Window or Boundary, with a shared index from the immutable history view.
    Indexed { index: Arc<dyn EffectiveMemos>, boundary_memo: Option<Text>, history_start_index: usize },
}

/// The `TaskRateLimiter` settings of one kind of experimental request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TaskLimits { pub per_minute: f64, pub concurrent: f64 }

impl TaskLimits {
    /// Why these limits start no task. TS throws for the first and waits without end for the second.
    fn error(self) -> Option<&'static str> {
        if self.concurrent > self.per_minute { Some("[HypaV3] maxConcurrentTasks must be less than tasksPerMinute") }
        else if !(self.concurrent > 0.0) { Some("[HypaV3] The number of concurrent requests must be greater than 0.") }
        else { None }
    }
}

/// The selected preset's settings, captured once before an invocation. Ratios keep JavaScript number arithmetic.
pub struct HypaV3Config {
    /// `maxResponse`.
    pub max_response: f64,
    pub memory_tokens_ratio: f64,
    pub extra_summarization_ratio: f64,
    pub max_chats_per_summary: f64,
    pub recent_memory_ratio: f64,
    pub similar_memory_ratio: f64,
    pub enable_similarity_correction: bool,
    pub preserve_orphaned_memory: bool,
    pub do_not_summarize_user_message: bool,
    pub summary_chunk_separator: Text,
    pub query_chat_count: f64,
    pub use_experimental_impl: bool,
    /// The experimental mode's limits. `None` where a model of the page serves one request at a time.
    pub summary_limits: Option<TaskLimits>,
    pub embedding_limits: Option<TaskLimits>,
    /// Whether `hypaModel` is a contextual embedding model (`isContextModel`), which groups chunks by summary.
    pub contextual_embedding: bool,
    pub prepared: Option<HypaV3PreparedHistory>,
}

const MEMORY_FIELD: &str = "hypaV3Data";
const OPEN: &str = "<Past Events Summary>\n";
const CLOSE: &str = "\n</Past Events Summary>";
const RRF_K: f64 = 60.0;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// `String(signal.reason)` in the WebView after the send's `controller.abort()`, which gives no reason.

/// One HypaV3 invocation. A completed or failed instance cannot run again: dependencies may already have done work.
pub struct HypaV3<T, R, S, G> {
    config: HypaV3Config,
    stored: Option<Value>,
    tokenizer: T,
    retrieval: R,
    summary: S,
    rng: G,
    paged_index: Option<Arc<dyn EffectiveMemos>>,
    started: bool,
    suspended: Option<(Box<State>, Dependency)>,
}

#[derive(Clone, Copy)]
enum Dependency { Tokenizer, Summary, Retrieval }

enum Reply { Count(u32), Summary(SummaryOutput), Retrieval(RetrievalOutput) }

enum Phase {
    /// Deducts the already summarized prefix `next..end`.
    Prefix { next: usize, end: usize },
    Empty,
    Loop,
    Batch { next: usize },
    Summary,
    Select,
    Important { next: usize },
    RecentStart,
    Recent,
    SimilarStart,
    Prepare,
    Queries,
    PrepareQueries,
    Correction,
    Query,
    Similar,
    RandomStart,
    Random,
    Final,
    FinalCount,
}

struct State {
    chats: Chats,
    memory: Memory,
    tokens: f64,
    max_context: f64,
    start: usize,
    reserved_tokens: f64,
    summarizing: bool,
    has_new_summary: bool,
    target: f64,
    available: f64,
    batch: Batch,
    batch_end: usize,
    batch_tokens: f64,
    /// Experimental mode validates the full reduction before issuing any summary requests.
    planned: OwnedVec<Batch>,
    next_batch: usize,
    /// The host holds the requests of every planned batch and answers them in order.
    together: bool,
    candidate: Option<PromptMessage>,
    selected: OwnedVec<bool>,
    important: OwnedVec<usize>,
    recent: OwnedVec<usize>,
    similar: OwnedVec<usize>,
    random: OwnedVec<usize>,
    reserved_recent: f64,
    consumed_recent: f64,
    reserved_similar: f64,
    consumed_similar: f64,
    reserved_random: f64,
    consumed_random: f64,
    /// Summary indexes the current selection walks, and its position.
    order: OwnedVec<usize>,
    cursor: usize,
    separator: Option<text::Separator>,
    /// Summary chunks: trimmed text and summary index.
    chunks: OwnedVec<(Text, usize)>,
    queries: OwnedVec<Text>,
    query_rows: OwnedVec<usize>,
    paragraph_weights: OwnedVec<f64>,
    query_index: usize,
    /// `simpleCC` totals per chunk, and the chunks in the order the first list inserted them.
    totals: OwnedVec<f64>,
    inserted: OwnedVec<usize>,
    phase: Phase,
}

enum Call {
    Count(usize), Candidate, Summarize(Text), SummarizeAll(Vec<Text>), SummarizeStaged, NextSummary, Prepare(Vec<Text>, Charge, Option<OwnedVec<usize>>),
    PrepareQueries(Vec<Text>, Charge), Query(Text),
}
enum Finish {
    /// An error with no stored change.
    Error(Text),
    /// An error returned with the working memory, which the caller persists.
    Memory(Text),
    Early,
    Complete(Value),
}
impl Finish {
    /// An error TS throws, after which it stores nothing.
    fn thrown(state: &State, error: Text) -> Self { if state.has_new_summary { Self::Memory(error) } else { Self::Error(error) } }
}
enum Next { Call(Call), Finish(Finish) }

fn text(value: &str, budget: &Budget) -> Result<Text, StageError> { Ok(Text::from_str(value, budget)?) }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }
fn system(content: Text) -> PromptMessage { PromptMessage::new(Role::System, content) }
fn limit() -> StageError { StageError::Limit(Cow::Borrowed("owned-bytes")) }

fn lift<T>(step: Step<T>, reply: fn(T) -> Reply) -> Step<Reply> {
    match step { Step::NeedsHost(request) => Step::NeedsHost(request), Step::Done(value) => Step::Done(reply(value)) }
}

fn concat(parts: &[&Text], budget: &Budget) -> Result<Text, StageError> {
    let mut result = text("", budget)?;
    for part in parts { result.append(part)?; }
    Ok(result)
}

fn prefixed(prefix: &str, message: &Text, budget: &Budget) -> Result<Text, StageError> { concat(&[&text(prefix, budget)?, message], budget) }

fn safe_integer(value: f64, minimum: f64) -> bool { value.fract() == 0.0 && value >= minimum && value <= MAX_SAFE_INTEGER }

/// `role: sanitized content` per message, joined by newlines (`:1733-1735`).
fn messages(chats: &Chats, positions: &[usize], budget: &Budget) -> Result<Text, StageError> {
    let mut input = text("", budget)?;
    let separator = text(": ", budget)?;
    let newline = text("\n", budget)?;
    for (index, &position) in positions.iter().enumerate() {
        budget.work(1)?;
        if index != 0 { input.append(&newline)?; }
        chats.with_row(position, budget, |chat| {
            input.append(&text(chat.role.name(), budget)?)?;
            input.append(&separator)?;
            input.append(&sanitize(&chat.content, budget)?)?;
            Ok(())
        })?;
    }
    Ok(input)
}

fn raw_memo(memos: &[(usize, Value)], position: usize) -> Option<usize> {
    memos.binary_search_by_key(&position, |(index, _)| *index).ok()
}

fn is(memo: &Option<Text>, value: &str) -> bool { memo.as_ref().is_some_and(|memo| memo.equals_ascii(value.as_bytes())) }

/// `(previous || 0) + addend`: a zero or NaN total restarts from zero.
fn accumulate(previous: f64, addend: f64) -> f64 { (if previous != 0.0 && !previous.is_nan() { previous } else { 0.0 }) + addend }

impl<T: TokenCounter + Send, R: Retrieval + Send, S: SummaryService + Send, G: Rng + Send> HypaV3<T, R, S, G> {
    /// `stored` is the room's `hypaV3Data` as captured, `None` when absent.
    pub fn new(config: HypaV3Config, stored: Option<Value>, tokenizer: T, retrieval: R, summary: S, rng: G) -> Self {
        Self { config, stored, tokenizer, retrieval, summary, rng, paged_index: None, started: false, suspended: None }
    }

    /// The index of the stored messages, for [`MemoryStage::select_paged_boundary`]. The run ignores it otherwise.
    pub fn with_paged_index(mut self, index: Arc<dyn EffectiveMemos>) -> Self {
        self.paged_index = Some(index);
        self
    }

    /// Remaining experimental batches while the current summary is waiting on the host.
    pub fn queued_summaries(&self) -> Option<usize> {
        let (state, Dependency::Summary) = self.suspended.as_ref()? else { return None };
        self.config.use_experimental_impl.then(|| state.planned.as_slice().len() - state.next_batch)
    }

    pub fn queued_embeddings(&self) -> Option<usize> {
        let (_, Dependency::Retrieval) = self.suspended.as_ref()? else { return None };
        if !self.config.use_experimental_impl { return None; }
        self.retrieval.queued_embeddings()
    }

    /// What the waiting run stores if it goes no further, once it made a summary.
    pub fn paid(&self, budget: &Budget) -> Result<Option<Vec<Effect>>, StageError> {
        let Some((state, _)) = self.suspended.as_ref().filter(|(state, _)| state.has_new_summary) else { return Ok(None) };
        let value = state.memory.copy(budget)?.encode(None, budget)?;
        Ok(Some(vec![Effect::ChatField { field: text(MEMORY_FIELD, budget)?, value }]))
    }

    /// Settings and stored-data checks before the first dependency call. `Err(output)` is a result decided here.
    fn admit(&mut self, chats: Chats, current_tokens: f64, max_context: f64, budget: &Budget)
        -> Result<Result<Box<State>, MemoryOutput>, StageError> {
        budget.check()?;
        let config = &self.config;
        if config.use_experimental_impl && matches!(config.prepared, Some(HypaV3PreparedHistory::Boundary { .. }
            | HypaV3PreparedHistory::Indexed { boundary_memo: Some(_), .. })) {
            let error = text("[HypaV3] Prepared history is unsupported by experimental Hypa V3", budget)?;
            return Ok(Err(MemoryOutput { chats: chats.on_error(), current_tokens, effects: Vec::new(), error: Some(error) }));
        }
        if config.recent_memory_ratio + config.similar_memory_ratio > 1.0 {
            let error = text("[HypaV3] The sum of Recent Memory Ratio and Similar Memory Ratio is greater than 1.", budget)?;
            return Ok(Err(MemoryOutput { chats: chats.on_error(), current_tokens, effects: Vec::new(), error: Some(error) }));
        }
        // The caller rounds both counts to whole messages, as TS does before it runs.
        if !safe_integer(config.max_chats_per_summary, 1.0) { return Err(invalid("hypa-v3-max-chats-per-summary")); }
        if !safe_integer(config.query_chat_count, 0.0) { return Err(invalid("hypa-v3-query-chat-count")); }
        let similar = config.similar_memory_ratio > 0.0;
        if similar && config.contextual_embedding != self.retrieval.is_contextual_summary() {
            return Err(invalid("hypa-v3-contextual-embedding"));
        }
        let separator = if similar { Some(separator(&config.summary_chunk_separator, budget)?) } else { None };
        let mut memory = Memory::decode(self.stored.take(), budget)?;
        let mut memos = KeyIndex::new();
        if !memory.summaries.as_slice().is_empty() {
            for position in 0..chats.len() {
                if let Some(key) = chats.memo_key(position, budget)? { memos.first(key, position, budget)?; }
            }
        }
        let (effective, indexed, greeting, boundary) = match &config.prepared {
            Some(HypaV3PreparedHistory::Window { effective_memos, greeting }) => (effective_memos.as_slice(), None, *greeting, None),
            Some(HypaV3PreparedHistory::Boundary { effective_memos, boundary_memo, history_start_index }) =>
                (effective_memos.as_slice(), None, false, Some((boundary_memo, *history_start_index))),
            Some(HypaV3PreparedHistory::Indexed { index, boundary_memo, history_start_index }) =>
                (&[][..], Some(index.as_ref()), boundary_memo.is_none() && index.greeting(), boundary_memo.as_ref().map(|memo| (memo, *history_start_index))),
            None => (&[][..], None, false, None),
        };
        let mut additional = KeyIndex::new();
        if !config.preserve_orphaned_memory || boundary.is_some() {
            for memo in effective { additional.first(Key::text(memo, budget)?, 0, budget)?; }
        }
        if !config.preserve_orphaned_memory {
            if greeting { additional.first(Key::memo(None, budget)?, 0, budget)?; }
            memory.clean(&memos, &additional, indexed, budget)?;
        }
        let tokens = current_tokens - config.max_response;
        let mut start = 0;
        let mut deducted = 0;
        // A strict index can only skip rows against a surviving boundary. The original
        // prepared API starts at zero when no summaries remain.
        if (indexed.is_some() && boundary.is_some()) || !memory.summaries.as_slice().is_empty() {
            // The latest summarized message that still exists.
            if let Some((boundary_memo, history_start_index)) = boundary {
                let last = memory.latest_memo(|memo| {
                    let Value::Text(memo) = memo else { return Ok(None) };
                    let present = match indexed {
                        Some(index) => {
                            budget.work(memo.len_units())?;
                            memo.as_unicode().and_then(|id| index.first_enabled_position(id)).is_some()
                        }
                        None => additional.get(&Key::text(memo, budget)?, budget)?.is_some(),
                    };
                    Ok(present.then(|| memo.equals(boundary_memo)))
                }, budget)?;
                if last != Some(true) || indexed.is_some_and(|index| !index.greeting() || index.floor() != 0) {
                    let error = text("[HypaV3] Prepared history summary boundary became stale", budget)?;
                    return Ok(Err(MemoryOutput { chats: chats.on_error(), current_tokens: tokens, effects: Vec::new(), error: Some(error) }));
                }
                start = history_start_index;
                deducted = start.min(chats.len());
            } else {
                let last = memory.latest_memo(|memo| Ok(match memo {
                    // Unlike the Set used for orphan cleanup, the boundary uses strict equality.
                    Value::Number(value) if value.is_nan() => None,
                    memo => match Key::of(memo, budget)? { Some(key) => memos.get(&key, budget)?, None => None },
                }), budget)?;
                if let Some(position) = last { start = position + 1; deducted = start; }
            }
        }
        drop(memos);
        drop(additional);
        Ok(Ok(Box::new(State {
            chats, memory, tokens, max_context, start,
            reserved_tokens: 0.0, summarizing: false, has_new_summary: false, target: 0.0, available: 0.0,
            batch: Batch::new(budget)?, batch_end: 0, batch_tokens: 0.0, planned: OwnedVec::new(budget)?, next_batch: 0, together: false,
            candidate: None,
            selected: OwnedVec::new(budget)?, important: OwnedVec::new(budget)?, recent: OwnedVec::new(budget)?,
            similar: OwnedVec::new(budget)?, random: OwnedVec::new(budget)?,
            reserved_recent: 0.0, consumed_recent: 0.0, reserved_similar: 0.0, consumed_similar: 0.0, reserved_random: 0.0, consumed_random: 0.0,
            order: OwnedVec::new(budget)?, cursor: 0, separator, chunks: OwnedVec::new(budget)?, queries: OwnedVec::new(budget)?,
            query_rows: OwnedVec::new(budget)?, paragraph_weights: OwnedVec::new(budget)?,
            query_index: 0, totals: OwnedVec::new(budget)?, inserted: OwnedVec::new(budget)?,
            phase: Phase::Prefix { next: 0, end: deducted },
        })))
    }

    fn take_batch(state: &mut State, budget: &Budget) -> Result<(), StageError> {
        state.batch = std::mem::replace(&mut state.planned.as_mut_slice()[state.next_batch], Batch::new(budget)?);
        state.next_batch += 1;
        state.phase = Phase::Summary;
        Ok(())
    }

    fn summarize_batch(state: &mut State, budget: &Budget) -> Result<Next, StageError> {
        let input = state.batch.input(&state.chats, budget)?;
        state.phase = Phase::Summary;
        Ok(Next::Call(Call::Summarize(input)))
    }

    fn candidate(state: &mut State, index: usize, budget: &Budget) -> Result<Next, StageError> {
        // Each candidate is counted with the separator that joins it into the memory prompt (`:1268-1271`).
        let content = concat(&[&*state.memory.text(index, budget)?, &text("\n\n", budget)?], budget)?;
        state.candidate = Some(system(content));
        Ok(Next::Call(Call::Candidate))
    }

    fn unused(state: &mut State, budget: &Budget) -> Result<(), StageError> {
        state.order = OwnedVec::new(budget)?;
        state.cursor = 0;
        for (index, &selected) in state.selected.as_slice().iter().enumerate() {
            budget.work(1)?;
            if !selected { state.order.push(index)?; }
        }
        Ok(())
    }

    fn select(state: &mut State, index: usize, list: fn(&mut State) -> &mut OwnedVec<usize>) -> Result<(), StageError> {
        state.selected.as_mut_slice()[index] = true;
        list(state).push(index)?;
        Ok(())
    }

    fn paragraphs(state: &mut State, recent: &[usize], budget: &Budget) -> Result<Next, StageError> {
        let mut delimiter = separator(&text("\n\n", budget)?, budget)?;
        let n = recent.len() as f64;
        for (i, &position) in recent.iter().enumerate() {
            let pieces = state.chats.with_row(position, budget, |chat| split(&chat.content, &mut delimiter, budget))?;
            let first = state.queries.as_slice().len();
            for piece in pieces.as_slice() {
                // Whitespace-only paragraphs are skipped. Whitespace inside a query is part of its identity.
                if !whitespace_only(piece, budget)? { state.queries.push(piece.copy(budget)?)?; }
            }
            let count = state.queries.as_slice().len() - first;
            let weight = (i as f64 + 1.0) / ((n * (n + 1.0)) / 2.0) / count as f64;
            for _ in 0..count { budget.work(1)?; state.paragraph_weights.push(weight)?; }
        }
        // Only embedding is deduplicated. Every occurrence contributes its own weight to simpleCC.
        let count = state.queries.as_slice().len();
        let charge = budget.reserve_owned(count.checked_mul(size_of::<Text>()).ok_or_else(limit)?)?;
        let mut unique = Vec::new();
        unique.try_reserve_exact(count).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
        let mut seen = KeyIndex::new();
        for query in state.queries.as_slice() {
            if seen.first(Key::text(query, budget)?, unique.len(), budget)?.is_none() {
                unique.push(query.copy(budget)?);
            }
        }
        state.phase = Phase::PrepareQueries;
        Ok(Next::Call(Call::PrepareQueries(unique, charge)))
    }

    fn next(&mut self, state: &mut State, budget: &Budget) -> Result<Next, StageError> {
        let config = &self.config;
        let random_ratio = 1.0 - config.recent_memory_ratio - config.similar_memory_ratio;
        loop {
            budget.work(1)?;
            let length = state.chats.len();
            match &mut state.phase {
                Phase::Prefix { next, end } => {
                    if *next < *end { return Ok(Next::Call(Call::Count(*next))); }
                    state.candidate = Some(system(concat(&[&text(OPEN, budget)?, &text(CLOSE, budget)?], budget)?));
                    state.phase = Phase::Empty;
                    return Ok(Next::Call(Call::Candidate));
                }
                Phase::Loop => {
                    if !state.summarizing || state.tokens <= state.target { state.phase = Phase::Select; continue; }
                    let query = config.query_chat_count;
                    if length.saturating_sub(state.start) as f64 <= query {
                        if state.tokens <= state.max_context { state.phase = Phase::Select; continue; }
                        let error = concat(&[&text("[HypaV3] Cannot summarize further: input token count (", budget)?,
                            &number_to_text(state.tokens, budget)?, &text(") exceeds max context size (", budget)?,
                            &number_to_text(state.max_context, budget)?, &text("), but minimum ", budget)?,
                            &number_to_text(query, budget)?, &text(" messages required.", budget)?], budget)?;
                        return Ok(Next::Finish(Finish::Memory(error)));
                    }
                    state.batch = Batch::new(budget)?;
                    state.batch_tokens = 0.0;
                    state.phase = Phase::Batch { next: state.start };
                }
                Phase::Batch { next } => {
                    // Both modes deduct skipped rows, but only standard V3 counts them toward the batch size.
                    let size = if config.use_experimental_impl { state.batch.positions.as_slice().len() } else { *next - state.start };
                    if size < config.max_chats_per_summary as usize && *next < length - config.query_chat_count as usize {
                        return Ok(Next::Call(Call::Count(*next)));
                    }
                    state.batch_end = *next;
                    // Stop when the batch would take the total below the target, unless it is over the limit (`:1166-1176`).
                    if state.tokens <= state.max_context && state.tokens - state.batch_tokens < state.target {
                        state.phase = Phase::Select;
                        continue;
                    }
                    if !state.batch.positions.as_slice().is_empty() {
                        state.batch.memos = unique(state.batch.memos.as_mut_slice(), budget)?;
                        if !config.use_experimental_impl { return Self::summarize_batch(state, budget); }
                        state.planned.push(std::mem::replace(&mut state.batch, Batch::new(budget)?))?;
                    }
                    state.tokens -= state.batch_tokens;
                    state.start = state.batch_end;
                    state.phase = Phase::Loop;
                }
                Phase::Select => {
                    if state.next_batch < state.planned.as_slice().len() {
                        if let Some(error) = config.summary_limits.and_then(TaskLimits::error) {
                            return Ok(Next::Finish(Finish::thrown(state, text(error, budget)?)));
                        }
                    }
                    if state.next_batch == 0 && state.planned.as_slice().len() > 1 && self.summary.runs_together()
                        && config.summary_limits.is_some_and(|limits| limits.concurrent > 1.0) {
                        state.together = true;
                        if matches!(state.chats, Chats::Paged(_)) {
                            Self::take_batch(state, budget)?;
                            return Ok(Next::Call(Call::SummarizeStaged));
                        }
                        let mut inputs = Vec::new();
                        for batch in state.planned.as_slice() { inputs.push(batch.input(&state.chats, budget)?); }
                        Self::take_batch(state, budget)?;
                        return Ok(Next::Call(Call::SummarizeAll(inputs)));
                    }
                    if state.next_batch < state.planned.as_slice().len() {
                        Self::take_batch(state, budget)?;
                        if state.together { return Ok(Next::Call(Call::NextSummary)); }
                        return Self::summarize_batch(state, budget);
                    }
                    let count = state.memory.summaries.as_slice().len();
                    if count == 0 { return Ok(Next::Finish(Finish::Early)); }
                    for _ in 0..count { budget.work(1)?; state.selected.push(false)?; }
                    state.phase = Phase::Important { next: 0 };
                }
                Phase::Important { next } => {
                    let count = state.memory.summaries.as_slice().len();
                    let mut index = *next;
                    while index < count && !state.memory.important(index, budget)? { index += 1; }
                    if index < count {
                        state.phase = Phase::Important { next: index };
                        return Self::candidate(state, index, budget);
                    }
                    state.phase = Phase::RecentStart;
                }
                Phase::RecentStart => {
                    state.reserved_recent = (state.available * config.recent_memory_ratio).floor();
                    if config.recent_memory_ratio > 0.0 {
                        Self::unused(state, budget)?;
                        state.cursor = state.order.as_slice().len();
                        state.phase = Phase::Recent;
                    } else { state.phase = Phase::SimilarStart; }
                }
                Phase::Recent => {
                    if state.cursor > 0 {
                        let index = state.order.as_slice()[state.cursor - 1];
                        return Self::candidate(state, index, budget);
                    }
                    state.phase = Phase::SimilarStart;
                }
                Phase::SimilarStart => {
                    state.reserved_similar = (state.available * config.similar_memory_ratio).floor();
                    if !(config.similar_memory_ratio > 0.0) { state.phase = Phase::RandomStart; continue; }
                    if random_ratio <= 0.0 { state.reserved_similar += state.reserved_recent - state.consumed_recent; }
                    let mut separator = state.separator.take().ok_or_else(|| invalid("hypa-v3-separator"))?;
                    Self::unused(state, budget)?;
                    state.chunks = OwnedVec::new(budget)?;
                    let mut groups = config.contextual_embedding.then(|| OwnedVec::new(budget)).transpose()?;
                    for &index in state.order.as_slice() {
                        let start = state.chunks.as_slice().len();
                        let pieces = split(&*state.memory.text(index, budget)?, &mut separator, budget)?;
                        for piece in pieces.as_slice() {
                            let trimmed = piece.trim(budget)?;
                            if trimmed.len_units() != 0 { state.chunks.push((trimmed, index))?; }
                        }
                        if let Some(groups) = &mut groups {
                            let length = state.chunks.as_slice().len() - start;
                            if length > 0 { groups.push(length)?; }
                        }
                    }
                    if config.use_experimental_impl {
                        if let Some(error) = config.embedding_limits.and_then(TaskLimits::error) {
                            return Ok(Next::Finish(Finish::thrown(state, text(error, budget)?)));
                        }
                    }
                    let count = state.chunks.as_slice().len();
                    // The outer Vec is charged while this policy owns it; the retrieval dependency owns it afterwards.
                    let charge = budget.reserve_owned(count.checked_mul(size_of::<Text>()).ok_or_else(limit)?)?;
                    let mut documents = Vec::new();
                    documents.try_reserve_exact(count).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
                    for (chunk, _) in state.chunks.as_slice() { documents.push(chunk.copy(budget)?); }
                    state.phase = Phase::Prepare;
                    return Ok(Next::Call(Call::Prepare(documents, charge, groups)));
                }
                Phase::Queries => {
                    // `chats.slice(-queryChatCount)` with non-blank content; `slice(-0)` is the whole history.
                    let query = config.query_chat_count as usize;
                    let first = if query == 0 { 0 } else { length.saturating_sub(query) };
                    let mut recent = OwnedVec::new(budget)?;
                    for position in first..length {
                        if !state.chats.with_row(position, budget, |chat| whitespace_only(&chat.content, budget))? { recent.push(position)?; }
                    }
                    if recent.as_slice().is_empty() { state.phase = Phase::RandomStart; continue; }
                    if config.use_experimental_impl { return Self::paragraphs(state, recent.as_slice(), budget); }
                    state.query_rows = recent;
                    state.query_index = 0;
                    if config.enable_similarity_correction && state.query_rows.as_slice().len() > 1 {
                        state.phase = Phase::Correction;
                        return Ok(Next::Call(Call::Summarize(messages(&state.chats, state.query_rows.as_slice(), budget)?)));
                    }
                    state.phase = Phase::Query;
                }
                Phase::Query => {
                    let rows = state.query_rows.as_slice();
                    if let Some(&position) = rows.get(state.query_index) {
                        let query = state.chats.with_row(position, budget, |chat| Ok(chat.content.copy(budget)?))?;
                        return Ok(Next::Call(Call::Query(query)));
                    }
                    if let Some(text) = state.queries.as_slice().get(state.query_index - rows.len()) {
                        let query = text.copy(budget)?;
                        return Ok(Next::Call(Call::Query(query)));
                    }
                    Self::rank(state, budget)?;
                    state.phase = Phase::Similar;
                }
                Phase::Similar => {
                    if state.cursor < state.order.as_slice().len() {
                        let index = state.order.as_slice()[state.cursor];
                        return Self::candidate(state, index, budget);
                    }
                    state.phase = Phase::RandomStart;
                }
                Phase::RandomStart => {
                    state.reserved_random = (state.available * random_ratio).floor();
                    if !(random_ratio > 0.0) { state.phase = Phase::Final; continue; }
                    let unused_recent = state.reserved_recent - state.consumed_recent;
                    let unused_similar = state.reserved_similar - state.consumed_similar;
                    state.reserved_random += unused_recent + unused_similar;
                    Self::unused(state, budget)?;
                    shuffle(state.order.as_mut_slice(), &mut self.rng, budget)?;
                    state.phase = Phase::Random;
                }
                Phase::Random => {
                    if state.cursor < state.order.as_slice().len() {
                        let index = state.order.as_slice()[state.cursor];
                        return Self::candidate(state, index, budget);
                    }
                    state.phase = Phase::Final;
                }
                Phase::Final => {
                    let mut content = text(OPEN, budget)?;
                    let separator = text("\n\n", budget)?;
                    let mut first = true;
                    for index in 0..state.selected.as_slice().len() {
                        budget.work(1)?;
                        if !state.selected.as_slice()[index] { continue; }
                        if !first { content.append(&separator)?; }
                        first = false;
                        content.append(&*state.memory.text(index, budget)?)?;
                    }
                    content.append(&text(CLOSE, budget)?)?;
                    state.candidate = Some(system(content));
                    state.phase = Phase::FinalCount;
                    return Ok(Next::Call(Call::Candidate));
                }
                Phase::Empty | Phase::Summary | Phase::Prepare | Phase::PrepareQueries | Phase::Correction | Phase::FinalCount =>
                    return Err(invalid("hypa-v3-phase")),
            }
        }
    }

    /// Experimental and contextual embeddings are positional. Standard text retrieval uses the first match.
    fn scores(&self, state: &State, results: &[ScoredDocument], budget: &Budget) -> Result<OwnedVec<f64>, StageError> {
        let mut scores = OwnedVec::new(budget)?;
        if self.config.contextual_embedding || self.config.use_experimental_impl {
            if results.len() != state.chunks.as_slice().len() { return Err(invalid("hypa-v3-retrieval-output")); }
            for result in results { budget.work(1)?; scores.push(result.score)?; }
            return Ok(scores);
        }
        let mut positions = KeyIndex::new();
        for (position, result) in results.iter().enumerate() {
            if let Some(document) = &result.document { positions.first(Key::text(document, budget)?, position, budget)?; }
        }
        for (chunk, _) in state.chunks.as_slice() {
            let position = positions.get(&Key::text(chunk, budget)?, budget)?.ok_or_else(|| invalid("hypa-v3-retrieval-output"))?;
            scores.push(results[position].score)?;
        }
        Ok(scores)
    }

    /// `simpleCC` accumulates each chat's share, split among its paragraphs for experimental V3.
    fn combine(&self, state: &mut State, results: Vec<ScoredDocument>, budget: &Budget) -> Result<(), StageError> {
        let scores = self.scores(state, &results, budget)?;
        drop(results);
        let lists = (state.query_rows.as_slice().len() + state.queries.as_slice().len()) as f64;
        let weight = if self.config.use_experimental_impl { state.paragraph_weights.as_slice()[state.query_index] }
            else { (state.query_index as f64 + 1.0) / ((lists * (lists + 1.0)) / 2.0) };
        if state.query_index == 0 {
            // The first scored list fixes the Map insertion order, including ties among hits and misses.
            let mut order = OwnedVec::new(budget)?;
            let count = scores.as_slice().len();
            if let Some(positions) = self.retrieval.document_order() {
                budget.work(positions.len())?;
                if positions.len() != count || positions.iter().any(|&i| i >= count) { return Err(invalid("hypa-v3-retrieval-output")); }
                order.extend(positions)?;
            } else {
                for index in 0..count { order.push(index)?; }
            }
            sort_descending(order.as_mut_slice(), &|index| scores.as_slice()[index], budget)?;
            state.inserted = order;
            state.totals = OwnedVec::new(budget)?;
            for &score in scores.as_slice() { budget.work(1)?; state.totals.push(accumulate(0.0, score * weight))?; }
        } else {
            for (total, &score) in state.totals.as_mut_slice().iter_mut().zip(scores.as_slice()) {
                budget.work(1)?;
                *total = accumulate(*total, score * weight);
            }
        }
        state.query_index += 1;
        Ok(())
    }

    /// Ranks the combined chunks, then `childToParentRRF` with `k = 60` (`:1925-1944`), into `order`.
    fn rank(state: &mut State, budget: &Budget) -> Result<(), StageError> {
        let totals = &state.totals;
        sort_descending(state.inserted.as_mut_slice(), &|chunk| totals.as_slice()[chunk], budget)?;
        let count = state.memory.summaries.as_slice().len();
        let mut slots: OwnedVec<Option<usize>> = OwnedVec::new(budget)?;
        for _ in 0..count { budget.work(1)?; slots.push(None)?; }
        let mut parents = OwnedVec::new(budget)?;
        let mut scores = OwnedVec::new(budget)?;
        for (child, &chunk) in state.inserted.as_slice().iter().enumerate() {
            budget.work(1)?;
            let parent = state.chunks.as_slice()[chunk].1;
            let term = 1.0 / (RRF_K + (child as f64 + 1.0));
            match slots.as_slice()[parent] {
                Some(slot) => { let score = &mut scores.as_mut_slice()[slot]; *score = accumulate(*score, term); }
                None => {
                    slots.as_mut_slice()[parent] = Some(parents.as_slice().len());
                    parents.push(parent)?;
                    scores.push(accumulate(0.0, term))?;
                }
            }
        }
        let mut order = OwnedVec::new(budget)?;
        for slot in 0..parents.as_slice().len() { order.push(slot)?; }
        sort_descending(order.as_mut_slice(), &|slot| scores.as_slice()[slot], budget)?;
        state.order = OwnedVec::new(budget)?;
        for &slot in order.as_slice() { state.order.push(parents.as_slice()[slot])?; }
        state.cursor = 0;
        state.chunks = OwnedVec::new(budget)?;
        Ok(())
    }

    fn accept(&self, state: &mut State, reply: Reply, budget: &Budget) -> Result<Option<Finish>, StageError> {
        budget.check()?;
        let config = &self.config;
        match (std::mem::replace(&mut state.phase, Phase::Loop), reply) {
            (Phase::Prefix { next, end }, Reply::Count(count)) => {
                state.tokens -= f64::from(count);
                state.phase = Phase::Prefix { next: next + 1, end };
            }
            (Phase::Empty, Reply::Count(count)) => {
                state.candidate = None;
                let empty = f64::from(count);
                let empty_reservation = if config.use_experimental_impl { 0.0 } else { empty };
                if state.memory.summaries.as_slice().is_empty() && state.tokens + empty_reservation <= state.max_context {
                    state.reserved_tokens = empty_reservation;
                } else {
                    state.reserved_tokens = (state.max_context * config.memory_tokens_ratio).floor();
                    state.available = state.reserved_tokens - empty;
                }
                state.tokens += state.reserved_tokens;
                state.summarizing = state.tokens > state.max_context;
                state.target = state.max_context * (1.0 - config.extra_summarization_ratio);
            }
            (Phase::Batch { next }, Reply::Count(count)) => {
                state.batch_tokens += f64::from(count);
                if let Some(memo) = state.chats.batch_memo(next, config.do_not_summarize_user_message, budget)? {
                    state.batch.positions.push(next)?;
                    state.batch.memos.push(memo)?;
                }
                state.phase = Phase::Batch { next: next + 1 };
            }
            (Phase::Summary, Reply::Summary(SummaryOutput::Success(summary))) => {
                let memos = std::mem::replace(&mut state.batch.memos, OwnedVec::new(budget)?);
                state.memory.append(summary, memos, budget)?;
                state.has_new_summary = true;
                if config.use_experimental_impl {
                    state.phase = Phase::Select;
                } else {
                    state.tokens -= state.batch_tokens;
                    state.start = state.batch_end;
                }
            }
            (Phase::Summary | Phase::Correction, Reply::Summary(SummaryOutput::Failed(error))) => {
                return Ok(Some(Finish::Memory(prefixed("[HypaV3] Summarization failed: ", &error, budget)?)));
            }
            (Phase::Important { next }, Reply::Count(count)) => {
                let count = f64::from(count);
                // The first oversize important summary ends the section (`:1273-1275`).
                if count > state.available { state.phase = Phase::RecentStart; }
                else {
                    Self::select(state, next, |state| &mut state.important)?;
                    state.available -= count;
                    state.phase = Phase::Important { next: next + 1 };
                }
            }
            (Phase::Recent, Reply::Count(count)) => {
                let count = f64::from(count);
                if count + state.consumed_recent > state.reserved_recent { state.phase = Phase::SimilarStart; }
                else {
                    let index = state.order.as_slice()[state.cursor - 1];
                    Self::select(state, index, |state| &mut state.recent)?;
                    state.consumed_recent += count;
                    state.cursor -= 1;
                    state.phase = Phase::Recent;
                }
            }
            (Phase::Prepare, Reply::Retrieval(RetrievalOutput::Prepared)) => { state.phase = Phase::Queries; }
            (Phase::PrepareQueries, Reply::Retrieval(RetrievalOutput::Prepared)) => { state.phase = Phase::Query; }
            (Phase::Correction, Reply::Summary(SummaryOutput::Success(summary))) => {
                state.queries.push(summary)?;
                state.phase = Phase::Query;
            }
            (Phase::Query, Reply::Retrieval(RetrievalOutput::Scored(results))) => {
                self.combine(state, results, budget)?;
                state.phase = Phase::Query;
            }
            (Phase::Similar, Reply::Count(count)) => {
                let count = f64::from(count);
                if count + state.consumed_similar > state.reserved_similar { state.phase = Phase::RandomStart; }
                else {
                    let index = state.order.as_slice()[state.cursor];
                    Self::select(state, index, |state| &mut state.similar)?;
                    state.consumed_similar += count;
                    state.cursor += 1;
                    state.phase = Phase::Similar;
                }
            }
            (Phase::Random, Reply::Count(count)) => {
                let count = f64::from(count);
                // An oversize random summary is skipped and the walk continues (`:1531-1537`).
                if count + state.consumed_random <= state.reserved_random {
                    let index = state.order.as_slice()[state.cursor];
                    Self::select(state, index, |state| &mut state.random)?;
                    state.consumed_random += count;
                }
                state.cursor += 1;
                state.phase = Phase::Random;
            }
            (Phase::FinalCount, Reply::Count(count)) => {
                state.tokens -= state.reserved_tokens;
                state.tokens += f64::from(count);
                if state.tokens > state.max_context {
                    let error = concat(&[&text("[HypaV3] Unexpected error: input token count (", budget)?, &number_to_text(state.tokens, budget)?,
                        &text(") exceeds max context size (", budget)?, &number_to_text(state.max_context, budget)?, &text(")", budget)?], budget)?;
                    return Ok(Some(Finish::thrown(state, error)));
                }
                let mut metrics = Value::Object(OwnedVec::new(budget)?);
                for (name, list) in [("lastImportantSummaries", &state.important), ("lastRecentSummaries", &state.recent),
                    ("lastSimilarSummaries", &state.similar), ("lastRandomSummaries", &state.random)] {
                    let mut indexes = OwnedVec::new(budget)?;
                    for &index in list.as_slice() { indexes.push(Value::Number(index as f64))?; }
                    metrics.define(text(name, budget)?, Value::Array(indexes), budget)?;
                }
                return Ok(Some(Finish::Complete(metrics)));
            }
            _ => return Err(invalid("hypa-v3-dependency-output")),
        }
        Ok(None)
    }

    /// A dependency error inside one of the policy's `try` blocks becomes a returned error with memory; a tokenizer
    /// failure elsewhere propagates as TS throws it, prefixed. A user abort reaches the pending summary or retrieval
    /// dependency as its cancellation, where TS's signal makes `throwIfAborted` throw inside those blocks, so the
    /// summaries made before it are returned too; a cancelled budget still ends the run with nothing. A cancel delivered
    /// to a pending tokenizer request is `Err(Cancelled)` and loses those summaries, and TS's tokenizer takes no signal:
    /// the owner answers every tokenizer request and delivers a user cancel only as the reply to the next summary or
    /// retrieval request.
    fn caught(state: &State, dependency: Dependency, error: StageError, budget: &Budget) -> Result<Finish, StageError> {
        if matches!(error, StageError::Cancelled) && matches!(dependency, Dependency::Summary | Dependency::Retrieval) && budget.check().is_ok() {
            let section = if matches!(dependency, Dependency::Summary) { "[HypaV3] Summarization failed: " } else { "[HypaV3] Similarity search failed: " };
            return Ok(Finish::Memory(prefixed(section, &text(ABORTED, budget)?, budget)?));
        }
        // A capability seen only after a new summary cannot fall back and repeat the request.
        if state.has_new_summary {
            if let StageError::Unsupported(name) = &error {
                let reason = match dependency {
                    Dependency::Summary => "[HypaV3] Summarization failed: ",
                    Dependency::Retrieval => "[HypaV3] Similarity search failed: ",
                    Dependency::Tokenizer => "[HypaV3] Tokenizer could not count memory: ",
                };
                return Ok(Finish::Memory(prefixed(reason, &text(name, budget)?, budget)?));
            }
        }
        let StageError::Host(message) = error else { return Err(error) };
        let message = Text::from_units(&message, budget)?;
        let section = match (dependency, &state.phase) {
            (Dependency::Summary, _) => "[HypaV3] Summarization failed: Error: ",
            (Dependency::Retrieval, _) | (Dependency::Tokenizer, Phase::Similar) => "[HypaV3] Similarity search failed: Error: ",
            (Dependency::Tokenizer, _) => return Err(StageError::Host(prefixed("[HypaV3] ", &message, budget)?.units().collect())),
        };
        Ok(Finish::Memory(prefixed(section, &message, budget)?))
    }

    /// Ends a run that cannot continue. It keeps the summaries the run made.
    fn stopped(&self, state: Box<State>, error: StageError, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        if !state.has_new_summary || budget.check().is_err() { return Err(error); }
        let message = ended("[HypaV3] ", &error, budget)?;
        self.finish(state, Finish::Memory(message), budget).map_err(|_| error)
    }

    fn finish(&self, mut state: Box<State>, finish: Finish, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        budget.check()?;
        let (message, metrics) = match finish {
            Finish::Error(error) => return Ok(Step::Done(MemoryOutput { chats: state.chats.on_error(), current_tokens: state.tokens,
                effects: Vec::new(), error: Some(error) })),
            Finish::Memory(error) => {
                let State { chats, memory, tokens, .. } = *state;
                let value = memory.encode(None, budget)?;
                let effects = vec![Effect::ChatField { field: text(MEMORY_FIELD, budget)?, value }];
                return Ok(Step::Done(MemoryOutput { chats: chats.on_error(), current_tokens: tokens, effects, error: Some(error) }));
            }
            Finish::Early if self.config.use_experimental_impl => (None, None),
            Finish::Early => (Some(system(concat(&[&text(OPEN, budget)?, &text(CLOSE, budget)?], budget)?)), None),
            Finish::Complete(metrics) => (Some(state.candidate.take().ok_or_else(|| invalid("hypa-v3-memory"))?), Some(metrics)),
        };
        // Gather the selected tail while the completed summaries can still go through stopped().
        let tail = state.chats.tail(state.start, message, budget);
        let (output, _charge) = match tail {
            Ok(tail) => tail,
            Err(error) => {
                drop(metrics);
                return self.stopped(state, error, budget);
            }
        };
        let State { memory, tokens, .. } = *state;
        let effects = vec![Effect::ChatField { field: text(MEMORY_FIELD, budget)?, value: memory.encode(metrics, budget)? }];
        Ok(Step::Done(MemoryOutput { chats: output, current_tokens: tokens, effects, error: None }))
    }

    fn deliver(&mut self, mut state: Box<State>, dependency: Dependency, step: Result<Step<Reply>, StageError>, budget: &Budget)
        -> Result<Result<Box<State>, Step<MemoryOutput>>, StageError> {
        let step = match step {
            Ok(step) => step,
            Err(error) => return Ok(Err(match Self::caught(&state, dependency, error, budget) {
                Ok(finish) => self.finish(state, finish, budget)?,
                Err(error) => self.stopped(state, error, budget)?,
            })),
        };
        match step {
            Step::NeedsHost(request) => Ok(Err(self.suspend(state, dependency, request))),
            Step::Done(reply) => match self.accept(&mut state, reply, budget) {
                Ok(Some(finish)) => Ok(Err(self.finish(state, finish, budget)?)),
                Ok(None) => Ok(Ok(state)),
                Err(error) => Ok(Err(self.stopped(state, error, budget)?)),
            },
        }
    }

    fn drive(&mut self, mut state: Box<State>, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        loop {
            let call = match self.next(&mut state, budget) {
                Ok(Next::Finish(finish)) => return self.finish(state, finish, budget),
                Ok(Next::Call(call)) => call,
                Err(error) => return self.stopped(state, error, budget),
            };
            budget.check()?;
            let (dependency, step) = match call {
                Call::Count(position) => (Dependency::Tokenizer,
                    state.chats.count(position, &mut self.tokenizer, budget).map(|step| lift(step, Reply::Count))),
                Call::Candidate => {
                    let candidate = state.candidate.as_ref().ok_or_else(|| invalid("hypa-v3-candidate"))?;
                    (Dependency::Tokenizer, self.tokenizer.count(TokenInput::Message(candidate), budget).map(|step| lift(step, Reply::Count)))
                }
                Call::Summarize(input) => (Dependency::Summary, self.summary.summarize(input, budget).map(|step| lift(step, Reply::Summary))),
                Call::SummarizeAll(inputs) => (Dependency::Summary, self.summary.summarize_all(inputs, budget).map(|step| lift(step, Reply::Summary))),
                Call::SummarizeStaged => {
                    let Chats::Paged(source) = &state.chats else { return Err(invalid("hypa-v3-staged-batch")) };
                    let batches = std::iter::once(&state.batch).chain(&state.planned.as_slice()[state.next_batch..]);
                    let mut inputs = batches.map(|batch| batch.input(&state.chats, budget));
                    let step = self.summary.summarize_staged(&mut inputs, source.batch(budget)?, budget);
                    (Dependency::Summary, step.map(|step| lift(step, Reply::Summary)))
                }
                Call::NextSummary => (Dependency::Summary, self.summary.following().map(|step| lift(step, Reply::Summary))),
                Call::Prepare(documents, charge, groups) => {
                    let step = match groups {
                        Some(lengths) => self.retrieval.prepare_groups(documents, lengths.as_slice(), budget),
                        None => self.retrieval.prepare(documents, budget),
                    };
                    drop(charge);
                    (Dependency::Retrieval, step.map(|step| lift(step, Reply::Retrieval)))
                }
                Call::PrepareQueries(queries, charge) => {
                    let step = self.retrieval.prepare_queries(queries, budget);
                    drop(charge);
                    (Dependency::Retrieval, step.map(|step| lift(step, Reply::Retrieval)))
                }
                Call::Query(query) => (Dependency::Retrieval, self.retrieval.query(query, budget).map(|step| lift(step, Reply::Retrieval))),
            };
            state = match self.deliver(state, dependency, step, budget)? { Ok(state) => state, Err(step) => return Ok(step) };
        }
    }

    fn begin(&mut self, chats: Chats, tokens: f64, max_context: f64, start: Option<usize>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        if self.started { return Err(invalid("hypa-v3-already-started")); }
        self.started = true;
        if let (Some(start), Some(HypaV3PreparedHistory::Boundary { history_start_index, .. }
            | HypaV3PreparedHistory::Indexed { history_start_index, .. })) = (start, &mut self.config.prepared) {
            *history_start_index = start;
        }
        match self.admit(chats, tokens, max_context, budget)? {
            Ok(state) => self.drive(state, budget),
            Err(output) => Ok(Step::Done(output)),
        }
    }

    fn suspend(&mut self, state: Box<State>, dependency: Dependency, request: HostRequest) -> Step<MemoryOutput> {
        self.suspended = Some((state, dependency));
        Step::NeedsHost(request)
    }
}

/// `unused.sort(() => Math.random() - 0.5)` (`:1524-1526`). V8 reads the comparator once per comparison; the stable
/// sort reads the key of its second operand first, so that read carries the draw and the other reads zero.
fn shuffle<G: Rng>(order: &mut [usize], rng: &mut G, budget: &Budget) -> Result<(), StageError> {
    let draw = Cell::new(true);
    let failure: RefCell<Option<StageError>> = RefCell::new(None);
    let rng = RefCell::new(rng);
    sort_descending(order, &|_| {
        if !draw.replace(!draw.get()) || failure.borrow().is_some() { return 0.0; }
        match rng.borrow_mut().random() {
            Ok(value) => value - 0.5,
            Err(error) => { *failure.borrow_mut() = Some(error.into()); 0.0 }
        }
    }, budget)?;
    match failure.into_inner() { Some(error) => Err(error), None => Ok(()) }
}

impl<T: TokenCounter + Send, R: Retrieval + Send, S: SummaryService + Send, G: Rng + Send> MemoryStage for HypaV3<T, R, S, G> {
    fn summary_boundary(&self) -> Option<usize> {
        match &self.config.prepared {
            Some(HypaV3PreparedHistory::Boundary { boundary_memo, effective_memos, .. }) =>
                Some(effective_memos.iter().position(|memo| memo.equals(boundary_memo)).map_or(0, |at| at + 1)),
            Some(HypaV3PreparedHistory::Indexed { index, boundary_memo: Some(memo), .. }) =>
                Some(memo.as_unicode().and_then(|id| index.first_enabled_position(id)).map_or(0, |(_, at)| at + 1)),
            _ => None,
        }
    }

    fn select_paged_boundary(&mut self, budget: &Budget) -> Result<Option<usize>, StageError> {
        let config = &self.config;
        // Without a query count the search reads every message.
        if config.prepared.is_some() || config.use_experimental_impl || !(config.query_chat_count >= 1.0) { return Ok(None); }
        let (Some(index), Some(stored)) = (&self.paged_index, &self.stored) else { return Ok(None) };
        let Some((start, memo)) = HistoryWindowMemos::indexed_summary_boundary(index.as_ref(), stored, config.preserve_orphaned_memory,
            config.query_chat_count, budget)? else { return Ok(None) };
        self.config.prepared = Some(HypaV3PreparedHistory::Indexed { index: index.clone(), boundary_memo: Some(text(&memo, budget)?),
            history_start_index: 0 });
        Ok(Some(start))
    }

    fn run_with_history(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Value)>, start: usize, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        self.begin(Chats::Resident { rows: input.chats, raw: raw_memos }, input.current_tokens, input.max_context_tokens, Some(start), budget)
    }

    fn run_paged(&mut self, source: Arc<dyn PreparedHistory>, current_tokens: f64, max_context: f64, start: usize, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        self.begin(Chats::Paged(source), current_tokens, max_context, Some(start), budget)
    }

    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.run_with_memos(input, OwnedVec::new(budget)?, budget)
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Value)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        self.begin(Chats::Resident { rows: input.chats, raw: raw_memos }, input.current_tokens, input.max_context_tokens, None, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        let (state, dependency) = self.suspended.take().ok_or_else(|| invalid("hypa-v3-not-suspended"))?;
        budget.check()?;
        let step = match dependency {
            Dependency::Tokenizer => self.tokenizer.resume(reply, budget).map(|step| lift(step, Reply::Count)),
            Dependency::Summary => self.summary.resume(reply, budget).map(|step| lift(step, Reply::Summary)),
            Dependency::Retrieval => self.retrieval.resume(reply, budget).map(|step| lift(step, Reply::Retrieval)),
        };
        match self.deliver(state, dependency, step, budget)? {
            Ok(state) => self.drive(state, budget),
            Err(step) => Ok(step),
        }
    }
}
