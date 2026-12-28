//! `runTrigger` (`src/ts/process/triggers.ts:1135-3073`) for the start, input, output and manual events, and the
//! display and request events with `displayMode` (`src/ts/process/scripts.ts:671-690`, `request/request.ts:283-310`).
//!
//! A display-mode run executes only the effects in its event's allowlist and edits `displayData`, which the request carries in
//! and the output carries out. Its `setVar` writes only `tempVars`, so it emits no effect and changes no message, its CBS
//! reads the conversation's chat variables and the trigger ID it found, and it makes no host request. The live streaming
//! row's run reads the detached conversation [`crate::input::TriggerInput::detach_display`] builds.
//!
//! Admission compiles every trigger the run can reach, through `v2RunTrigger` included, and declines what this stage
//! does not run before anything else happens. The triggers then run with CBS through the scoped processor, regular
//! expressions through the pattern engine and `Math.random` through the runner's source. The host is reached for token
//! counts, a `v2RunLLM` or `runLLM` model request, a `v2CheckSimilarity` or `checkSimilarity` search, the Lua call of
//! a `triggerlua` effect, the dialog of an alert effect and the timer of `v2Wait`, where the run waits with its state
//! held by the runner, and for the system prompt counts TS makes at the end of every invocation. The model request, the
//! search's embeddings, the Lua call and the dialog commit (`HostKind::commits`).
//!
//! The lorebook, character, persona and global-note effects read and write each invocation's copy of the character,
//! as `runTrigger` clones it. Their writes leave as [`Effect::CharacterValue`] and [`Effect::PersonaPrompt`] for an
//! owner that stores them ([`TriggerRun::with_records`]); without one, admission declines them.
//!
//! [`admit`] is that admission alone, for an owner that has to know before its own first request: the output trigger
//! runs after the provider request, so its owner admits it over the records it holds before sending. `run` repeats
//! every check over the records it runs on.
//!
//! A decline is `StageError::Unsupported` and leaves nothing behind, so the owner runs TS on the original data. A
//! decline is allowed until a host request TS could not repeat has gone out (`HostKind::commits`), and the plugin
//! tokenizer counts this stage requests are not one. Effects leave the run only through `take_effects` while a request
//! is pending and through `Done`, so a condition the run itself reaches before then (a CBS result, a parsed variable, a
//! value the stage IR cannot carry, a count that declines) discards the pending effects and console output, and the
//! owner drops the ones it took. The processor saw those writes through `apply` and is discarded with the run. After a
//! request that commits the same condition is `StageError::Invalid` with the same name, a terminal failure. On a
//! terminal failure `take_effects` returns the variable and author note writes and drops the message edits, as TS
//! commits a failed run without its messages (`commitWithoutMessages`, `:3063-3067`).
//!
//! The caller of a display run reads its ending as `src/ts/process/scripts.ts:684-689` does:
//! - `Done` with `display` text: the caller shows it. `display` is `None` when the run returned early or when
//!   `displayData` ends nullish or as a value that is not text (a number, boolean, array or object), and the caller
//!   keeps its own data, as after a failed run. TS passes such a value on, which fails later in `containsCbs`.
//! - `temp_vars` is the request's `tempVars` object as the run left it, on `Done` only; an error ending returns none.
//!   No TS caller passes `tempVars` to a display run.
//! - `StageError::Invalid` (a TS throw) and `StageError::Limit` both mean the caller keeps its data and its trigger ID,
//!   as the caller's `catch` does; the run emitted nothing. `StageError::Unsupported` leaves the run to TS.
//! - `current_trigger_id` is the previous ID: a display run sets none.

use crate::input::{MessageIds, TriggerInput};
use crate::js::{
    array, case, code_points, concat, copy_value, count_text, equals, has_own, index_of, into_elements, join, key_index, literal,
    number_index, number_of, own_entries, parse, parse_float, property, relative, same_value_zero, split, strict, stringify,
    text, text_array, to_string, units, unsupported, Property,
};
use crate::script::{self, bracketed, Alert, Body, Command, CommandKind, Condition, Cut, Left, Location, Op, Program, Selector, Src, VarType};
use crate::vars::{identical, Locals, Var, Variables};
use risunest_cbs_experimental::cbs::processor::Calculator;
use risunest_ir::budget::{Budget, Error, OwnedVec};
use risunest_ir::chat::{MessageRole, PromptMessage, Role};
use risunest_ir::chat_ml::parse_chat_ml;
use risunest_ir::num::{number_to_text, to_number};
use risunest_ir::provider::OutputShape;
use risunest_ir::rng::Rng;
use risunest_ir::writes::{same_name, Writes};
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, LuaCall, LuaDeadline, LuaMode, LuaReply, LuaTrigger, LuaView, MessageEdit, PageCall, Pattern, PatternEngine,
    ScopedTextProcessor, StageError, Step, SubRequest, TextContext, TextScope, TextVariables, TokenCounter, TokenInput,
    TriggerCbsVariables, TriggerMode, TriggerOutput, TriggerRequest, TriggerRunner,
};
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use risunest_records::edits::{window_at_index, window_index, window_slice, window_splice_index};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use risunest_ir::stage::SimilaritySearch;

/// What a run's dependencies decide before it starts: the counter's own decline ([`TokenCounter::decline`]), whether
/// a [`SimilaritySearch`] is wired, whether the owner answers [`HostRequest::Llm`] and [`HostRequest::Lua`], and
/// whether it acts on the `stop_sending` and `send_ai_prompt` outcomes. TS reads `stopSending` after the start trigger
/// (`src/ts/process/index.svelte.ts:1908`) and `sendAIprompt` after the output trigger
/// (`src/ts/process/generationResponseApplication.ts:294`, `:545`). The default has no search, no model host and no
/// Lua host and acts on both outcomes.
#[derive(Debug, Clone, Copy)]
pub struct Dependencies {
    pub tokenizer: Option<&'static str>,
    pub similarity: bool,
    /// Without it a low-level `v2RunLLM` or `runLLM` declines (`trigger-effect-v2RunLLM`, `trigger-effect-runLLM`).
    pub llm: bool,
    /// Without it a `triggerlua` effect declines (`trigger-effect-triggerlua`). Any Lua call can stop the send
    /// (`stopChat()` or a handler returning `false`), so with Lua and without `stop_sending` a run that reaches one
    /// declines `trigger-stop-sending`.
    pub lua: bool,
    /// Without it `v2StopPromptSending` or v1 `stop` declines (`trigger-stop-sending`).
    pub stop_sending: bool,
    /// Without it a low-level `v2SendAIprompt` or v1 `sendAIprompt` declines (`trigger-send-ai-prompt`).
    pub send_ai_prompt: bool,
    /// The owner stores the [`Effect::CharacterValue`] and [`Effect::PersonaPrompt`] writes. Without it each of the nine
    /// lorebook, character, persona and global-note writes declines as `trigger-effect-<type>`.
    pub records: bool,
    /// The owner answers [`HostRequest::Page`]. Without it `v2ShowAlert`, `v2GetAlertInput`, `v2GetAlertSelect` and a
    /// low-level v1 `showAlert` of a known `alertType` decline (`trigger-effect-<type>`). Every owner answers the
    /// [`HostRequest::Wait`] of `v2Wait`.
    pub page: bool,
}

impl Default for Dependencies {
    fn default() -> Self { Self { tokenizer: None, similarity: false, llm: false, lua: false, stop_sending: true, send_ai_prompt: true, records: false, page: false } }
}

/// Takes the display refreshes of a run as [`TriggerRun::take_refreshes`] names them.
pub type RefreshSink = Arc<dyn Fn(Option<&Value>) + Send + Sync>;

/// One `runTrigger` call over a [`TriggerInput`]: build it per run, call [`TriggerRunner::run`] once and drive it
/// to the end. `P` evaluates CBS against the trigger variables, `C` counts tokens, `E` compiles regular expressions,
/// `R` is `Math.random` and `I` draws the ids of appended messages. Without [`TriggerRun::with_similarity`] a run that
/// reaches `v2CheckSimilarity` declines, without [`TriggerRun::with_llm`] one that reaches `v2RunLLM` does, and without
/// [`TriggerRun::with_lua`] one that reaches `triggerlua` does.
pub struct TriggerRun<P, C, E, R, I> {
    input: TriggerInput,
    processor: P,
    counter: C,
    patterns: E,
    rng: R,
    ids: I,
    phase: Phase,
    effects: Pending,
    console: Vec<Value>,
    refreshes: Vec<Option<Value>>,
    refresh: Option<RefreshSink>,
    sends: Vec<Text>,
    rejected: Option<(Text, Text)>,
    stop: Option<Arc<AtomicBool>>,
    /// A request TS could not repeat has gone out (`risunest_ir::stage::HostKind::commits`).
    committed: bool,
    buffered_output: bool,
    keep_failed_variables: bool,
    similarity: Option<Box<dyn SimilaritySearch + Send>>,
    llm: bool,
    lua: bool,
    stop_sending: bool,
    send_ai_prompt: bool,
    /// From the start of the effects to their end.
    running: Option<Running>,
    tokens: Option<Tokens>,
    records: bool,
    page: bool,
    loop_pauses: bool,
}

/// The writes the owner has not taken.
#[derive(Default)]
struct Pending {
    writes: Writes,
    /// Where the writes stand that the processor has not read.
    unread: Vec<usize>,
}

impl Pending {
    fn clear(&mut self) { *self = Self::default(); }

    fn record(&mut self, effect: Effect) {
        let at = self.writes.push(effect);
        self.unread.push(at);
    }
}

/// A run between its start and the end of its effects, kept by the runner while an effect waits for the host.
struct Running {
    mode: &'static str,
    /// The request's `manualName` as given, which a Lua effect of a manual run passes to `runScripted`.
    manual_name: Option<Text>,
    program: Program,
    top: Selector,
    temp_vars: Option<Value>,
    /// Out of the runner while the interpreter holds it.
    state: Option<State>,
    waiting: Option<Waiting>,
    stored: Stored,
}

/// What a waiting run does with the host's answer.
enum Waiting {
    /// A `v2Tokenize` count, for the variable TS parsed before it awaited `tokenize`.
    Count(Text),
    /// A `v2RunLLM` reply, stored under this `outputVar`, which TS parses once the reply is in; or, `legacy`, a
    /// `runLLM` reply stored under its `inputVar` as written.
    Llm { output: Text, legacy: bool },
    /// A `v2CheckSimilarity` or `checkSimilarity` search, stored the same way.
    Similarity { output: Text, legacy: bool },
    /// A `triggerlua` call, whose writes go through the trigger's `setVar` and chat once it returns.
    Lua,
    /// A notice, which stores nothing, or the timer of `v2Wait`.
    Page,
    /// A dialog's answer, stored as it is under `output`, which `parse` says TS parses once the answer is in; v1
    /// `showAlert` parsed it before.
    Dialog { output: Text, parse: bool },
    /// A dialog of a command, whose answer is the next command's pipe.
    Pipe,
    /// The pause of a long loop.
    Loop,
}

#[derive(Clone, Copy)]
enum Wait { Count, Llm, Similarity, Lua, Page }

impl Waiting {
    fn wait(&self) -> Wait {
        match self {
            Self::Count(_) => Wait::Count,
            Self::Llm { .. } => Wait::Llm,
            Self::Similarity { .. } => Wait::Similarity,
            Self::Lua => Wait::Lua,
            Self::Page | Self::Dialog { .. } | Self::Pipe | Self::Loop => Wait::Page,
        }
    }
}

/// The host's answer to a waiting effect.
enum Answer { Count(u32), Llm(HostReply), Similarity(Vec<Text>), Lua(HostReply), Page(HostReply) }

/// What the interpreter carries from one call to the next.
struct State {
    stack: Vec<Invocation>,
    chat: Chat,
    vars: Variables,
    system: [Text; 3],
    current_id: Option<Text>,
    queue: Vec<Text>,
    /// A display run's `arg.displayData`.
    shown: Option<Var>,
}

#[derive(Debug, Clone, Copy)]
enum Phase { Ready, Host { flush_variables: bool }, Done, Declined, Failed }

struct Tokens {
    /// The system prompt texts in the order TS tokenizes them: each nested invocation's, then the run's own.
    queue: Vec<Text>,
    next: usize,
    /// The run's own texts start here; nested counts are not added (`:1980-1985`).
    counted_from: usize,
    total: u32,
    output: Option<TriggerOutput>,
}

impl<P, C, E, R, I> TriggerRun<P, C, E, R, I>
where P: ScopedTextProcessor + Calculator, C: TokenCounter, E: PatternEngine, R: Rng, I: MessageIds {
    pub fn new(input: TriggerInput, processor: P, counter: C, patterns: E, rng: R, ids: I) -> Self {
        Self { input, processor, counter, patterns, rng, ids, phase: Phase::Ready, effects: Pending::default(), console: Vec::new(),
            refreshes: Vec::new(), refresh: None, sends: Vec::new(), rejected: None, stop: None,
            committed: false, buffered_output: false, keep_failed_variables: true, similarity: None, llm: false, lua: false, stop_sending: true, send_ai_prompt: true, running: None,
            tokens: None, records: false, page: false, loop_pauses: false }
    }

    /// The search `v2CheckSimilarity` runs.
    pub fn with_similarity(mut self, search: Box<dyn SimilaritySearch + Send>) -> Self {
        self.similarity = Some(search);
        self
    }

    /// The owner answers the [`HostRequest::Llm`] a low-level `v2RunLLM` or `runLLM` makes.
    pub fn with_llm(mut self) -> Self {
        self.llm = true;
        self
    }

    /// The owner answers the [`HostRequest::Lua`] a `triggerlua` effect makes.
    pub fn with_lua(mut self) -> Self {
        self.lua = true;
        self
    }

    /// For an owner that does not act on [`TriggerOutput::stop_sending`]: a run that can set it declines in admission.
    /// The native Send route acts on it and leaves this switch on.
    pub fn without_stop_sending(mut self) -> Self {
        self.stop_sending = false;
        self
    }

    /// The owner does not act on [`TriggerOutput::send_ai_prompt`], so a run that can set it declines in admission.
    pub fn without_send_ai_prompt(mut self) -> Self {
        self.send_ai_prompt = false;
        self
    }

    /// The buffered Send owner has already issued its provider request. Keep completed variable writes
    /// on a failed complete-chat trigger, and limit the run to edits the reply receipt can save. Nothing is left to
    /// stop, and nothing reads the token count of the system prompts, which this run does not make.
    /// A failed window drops its pending chat draft. Character and persona writes survive in either mode.
    pub fn for_buffered_output(mut self, keep_failed_variables: bool) -> Self {
        self.committed = true;
        self.buffered_output = true;
        self.keep_failed_variables = keep_failed_variables;
        self.stop_sending = false;
        self
    }

    /// The owner stores the record writes ([`Dependencies::records`]).
    pub fn with_records(mut self) -> Self {
        self.records = true;
        self
    }

    /// The owner answers the [`HostRequest::Page`] an alert or image effect makes.
    pub fn with_page_calls(mut self) -> Self {
        self.page = true;
        self
    }

    /// Once `stop` is set, no further effect starts and the run ends with what it did, as an aborted `arg.generation`
    /// ends it.
    pub fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// The owner answers a [`HostRequest::Wait`] after every 101 rounds of loops in one trigger, where TypeScript lets the
    /// page go on. Such a pause stores no variables ([`TriggerRunner::pauses_loop`]).
    pub fn with_loop_pauses(mut self) -> Self {
        self.loop_pauses = true;
        self
    }

    /// Hands over each display refresh whenever the run stops for the host or ends, for an owner that keeps the run
    /// behind [`TriggerRunner`].
    pub fn with_refresh_sink(mut self, sink: RefreshSink) -> Self {
        self.refresh = Some(sink);
        self
    }

    /// The display refreshes asked for since the last call: the message index of `v2UpdateChatAt`, or none for
    /// `v2UpdateGUI`. The page makes them.
    pub fn take_refreshes(&mut self) -> Vec<Option<Value>> { std::mem::take(&mut self.refreshes) }

    /// The arguments of the `/multisend` commands a manual or input run reached, in order. The conversation is still this
    /// run's, so its owner sends them once the run has ended. Any other run belongs to a generation, which only adds the
    /// messages.
    pub fn take_sends(&mut self) -> Vec<Text> { std::mem::take(&mut self.sends) }

    /// The source and flags of the last pattern the RegExp constructor rejects, which names them in its error.
    pub fn rejected_pattern(&self) -> Option<&(Text, Text)> { self.rejected.as_ref() }

    fn dependencies(&self) -> Dependencies {
        Dependencies { tokenizer: self.counter.decline(), similarity: self.similarity.is_some(), llm: self.llm, lua: self.lua,
            stop_sending: self.stop_sending, send_ai_prompt: self.send_ai_prompt, records: self.records, page: self.page }
    }

    /// The values `v2ConsoleLog` passes to `console.log`, in order. The stage IR has no log channel, so the owner prints
    /// them.
    pub fn console_log(&self) -> &[Value] { &self.console }

    pub fn into_parts(self) -> (P, C, E, R, I) { (self.processor, self.counter, self.patterns, self.rng, self.ids) }

    fn settle(&mut self, result: Result<Step<TriggerOutput>, StageError>) -> Result<Step<TriggerOutput>, StageError> {
        if !matches!(result, Ok(Step::NeedsHost(_))) { self.running = None; }
        if let Some(refresh) = &self.refresh {
            for row in self.refreshes.drain(..) { refresh(row.as_ref()); }
        }
        match result {
            Ok(Step::NeedsHost(request)) => {
                let searching = matches!(self.running.as_ref().and_then(|running| running.waiting.as_ref()), Some(Waiting::Similarity { .. }));
                let flush_variables = searching || !self.pauses_loop() && matches!(&request, HostRequest::Wait { .. } | HostRequest::Llm(_)
                    | HostRequest::Page(PageCall::Input { .. } | PageCall::Select { .. } | PageCall::Image { .. }));
                self.phase = Phase::Host { flush_variables };
                // What such a wait stores is read back as the conversation holds it.
                if let Some(state) = self.running.as_mut().and_then(|running| running.state.as_mut()).filter(|_| flush_variables) {
                    state.vars.flush_variables();
                }
                self.committed |= request.kind().commits();
                Ok(Step::NeedsHost(request))
            }
            Ok(Step::Done(output)) => {
                self.phase = Phase::Done;
                Ok(Step::Done(output))
            }
            // Before a request that commits, the owner drops the effects it took and the pending ones are dropped here.
            Err(StageError::Unsupported(name)) if !self.committed => {
                self.phase = Phase::Declined;
                self.tokens = None;
                self.effects.clear();
                self.console.clear();
                Err(StageError::Unsupported(name))
            }
            Err(StageError::Unsupported(name)) => {
                self.phase = Phase::Failed;
                Err(StageError::Invalid(name))
            }
            Err(error) => {
                self.phase = Phase::Failed;
                Err(error)
            }
        }
    }

    fn start(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        let admitted = admission(&self.input, &request, self.dependencies(), self.buffered_output, budget)?;
        let empty = || literal("", budget);
        let Some(Admitted { mode, display, program, top, vars, chat }) = admitted else {
            // `runTrigger` returns null before it sets the trigger ID.
            let previous = copy_text(self.input.previous_trigger_id.as_ref(), budget)?;
            return Ok(Step::Done(TriggerOutput { system_prompt_start: empty()?, system_prompt_history_end: empty()?,
                system_prompt_end: empty()?, effects: Vec::new(), tokens: 0, stop_sending: false, send_ai_prompt: false,
                display: None, temp_vars: request.temp_vars, current_trigger_id: previous }));
        };
        // A display run leaves `CurrentTriggerIdStore` as it is (`:1216-1220`), so its CBS reads the previous ID; the
        // live streaming row's parser context has none (`src/ts/cbs.ts:266-272`).
        let current_id = match (display, self.input.transient_display) {
            (false, _) => copy_text(request.trigger_id.as_ref().filter(|id| id.len_units() != 0), budget)?,
            (true, false) => copy_text(self.input.previous_trigger_id.as_ref(), budget)?,
            (true, true) => None,
        };
        let shown = display.then(|| match request.display {
            Some(text) => Var::text(text),
            None => Var { value: Value::Undefined, id: 0 },
        });
        let commands = reachable(&program, |op| matches!(op, Op::Command { .. }));
        let own = Records::new(&self.input, reachable(&program, records), commands || reachable(&program, |op| matches!(op, Op::Lua { .. })), budget)?;
        let state = State { stack: vec![Invocation::new(Target::Top, 0, false, own)], chat, vars, system: [empty()?, empty()?, empty()?],
            current_id, queue: Vec::new(), shown };
        self.running = Some(Running { mode, manual_name: request.manual_name, program, top, temp_vars: request.temp_vars,
            state: Some(state), waiting: None, stored: Stored::new(&self.input, commands, budget)? });
        self.interpret(None, budget)
    }

    /// Runs the effects on from where the run stands, first storing `answer` for the effect that waited for it.
    fn interpret(&mut self, answer: Option<Answer>, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        let running = self.running.as_mut().ok_or_else(|| invalid("trigger-run"))?;
        let Running { mode, manual_name, program, top, state, waiting, stored, .. } = running;
        let State { mut stack, chat, vars, system, current_id, queue, shown } = state.take().ok_or_else(|| invalid("trigger-run"))?;
        // Every effect the runner still holds has reached the processor.
        self.effects.unread.clear();
        let mut run = Interp {
            program, top, mode: *mode, manual_name: manual_name.as_ref(), input: &self.input, chat, vars, system,
            effects: &mut self.effects, processor: &mut self.processor, counter: &mut self.counter,
            similarity: self.similarity.as_deref_mut(), patterns: &mut self.patterns, rng: &mut self.rng, ids: &mut self.ids,
            console: &mut self.console, refreshes: &mut self.refreshes, sends: &mut self.sends, rejected: &mut self.rejected, stop: self.stop.as_deref(), current_id, queue, budget, called: None, site: None, waiting: None,
            buffered_output: self.buffered_output, record_writes: self.records, loop_pauses: self.loop_pauses, shown, returned: false, stored,
        };
        if let Some(answer) = answer {
            let waited = waiting.take().ok_or_else(|| invalid("trigger-waiting"))?;
            let frame = &mut stack.last_mut().ok_or_else(|| invalid("trigger-stack"))?.frame;
            run.answer(frame, waited, answer)?;
        }
        let flow = run.invoke(&mut stack)?;
        let Interp { chat, vars, mut system, current_id, queue, shown, returned, .. } = run;
        let invoked = match flow {
            Flow::Waiting { waiting: next, request } => {
                if self.buffered_output && self.lua && self.records {
                    // Draining must be infallible, even after cancellation. Only take_effects confirms delivery.
                    stored.publishing.clear();
                    for effect in self.effects.writes.iter().filter(|effect| output_record(effect)) {
                        stored.publishing.push(effect.copy(budget)?);
                    }
                }
                *state = Some(State { stack, chat, vars, system, current_id, queue, shown });
                *waiting = Some(next);
                return Ok(Step::NeedsHost(request));
            }
            Flow::Done(invoked) => invoked,
        };
        let Running { mode, temp_vars, .. } = self.running.take().ok_or_else(|| invalid("trigger-run"))?;
        // An early return hands its caller no result, and the conversation commits without the message edits.
        if returned && shown.is_none() {
            self.effects.writes.take_if(|effect| matches!(effect, Effect::Message(_)));
            for text in &mut system { *text = literal("", budget)?; }
        }
        let [start, history_end, end] = system;
        let mut queue = if self.buffered_output { Vec::new() } else { queue };
        let counted_from = queue.len();
        for text in [&start, &history_end, &end] {
            if text.len_units() != 0 && !self.buffered_output { queue.push(text.copy(budget)?); }
        }
        // Only a manual run keeps the ID it set (`:1216-1220`, `:3062`).
        let current_trigger_id = if mode == "manual" { current_id } else { copy_text(self.input.previous_trigger_id.as_ref(), budget)? };
        // Request edits stay private until the entire run succeeds. An early return keeps the caller's original data.
        let (display, temp_vars) = match shown {
            Some(shown) => {
                let display = match shown.value {
                    Value::Text(text) if !returned => Some(text),
                    rows @ Value::Array(_) if mode == "request" && !returned => Some(stringify(&rows, budget)?),
                    _ => None,
                };
                (display, vars.temp_object(budget)?)
            }
            None => (None, temp_vars),
        };
        let output = TriggerOutput { system_prompt_start: start, system_prompt_history_end: history_end, system_prompt_end: end,
            effects: Vec::new(), tokens: 0, stop_sending: invoked.stop, send_ai_prompt: invoked.send_ai, display,
            temp_vars, current_trigger_id };
        self.tokens = Some(Tokens { queue, next: 0, counted_from, total: 0, output: Some(output) });
        self.count(budget)
    }

    fn count(&mut self, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        loop {
            let tokens = self.tokens.as_mut().ok_or(StageError::Invalid(Cow::Borrowed("trigger-tokens")))?;
            if tokens.next == tokens.queue.len() {
                let mut output = tokens.output.take().ok_or(StageError::Invalid(Cow::Borrowed("trigger-tokens")))?;
                output.tokens = tokens.total;
                output.effects = self.effects.writes.take();
                self.tokens = None;
                return Ok(Step::Done(output));
            }
            match self.counter.count(TokenInput::Text(&tokens.queue[tokens.next]), budget)? {
                Step::Done(count) => self.counted(count),
                Step::NeedsHost(request) => return Ok(Step::NeedsHost(request)),
            }
        }
    }

    fn counted(&mut self, count: u32) {
        if let Some(tokens) = self.tokens.as_mut() {
            if tokens.next >= tokens.counted_from { tokens.total = tokens.total.saturating_add(count); }
            tokens.next += 1;
        }
    }
}

/// What admission hands the run: the event, the compiled program with its top selection, and the conversation state.
struct Admitted { mode: &'static str, display: bool, program: Program, top: Selector, vars: Variables, chat: Chat }

/// The event, the compiled program and its top selection of one request, before any dependency is consulted.
struct Compiled { mode: &'static str, display: bool, program: Program, top: Selector }

// The declines the request and the stored triggers decide; `None` when no trigger is stored.
fn compile(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<Option<Compiled>, StageError> {
    budget.check()?;
    // Only the display and request callers pass `displayMode`.
    let (mode, display) = match (request.mode, request.display_mode) {
        (TriggerMode::Start, false) => ("start", false),
        (TriggerMode::Manual, false) => ("manual", false),
        (TriggerMode::Output, false) => ("output", false),
        (TriggerMode::Input, false) => ("input", false),
        (TriggerMode::Display, true) => ("display", true),
        (TriggerMode::Request, true) => ("request", true),
        _ => return Err(invalid("trigger-display-flag")),
    };
    if input.transient_display && request.mode != TriggerMode::Display { return Err(invalid("trigger-transient-display")); }
    // A display run has no conversation access, so its CBS reads the conversation without the trigger's variables
    // (`:1435-1438`); every other run here has one.
    match (request.cbs_variables, display) {
        (TriggerCbsVariables::Conversation, false) => return Err(unsupported("trigger-cbs-variables")),
        (TriggerCbsVariables::TriggerScope, true) => return Err(invalid("trigger-display-cbs-variables")),
        _ => {}
    }
    let top = match request.manual_name.as_ref().filter(|name| name.len_units() != 0) {
        Some(name) => Selector::Name(name.copy(budget)?),
        None => Selector::Mode(mode),
    };
    Ok(script::admit(input, top, request.mode, budget)?.map(|(program, top)| Compiled { mode, display, program, top }))
}

/// Whether an effect of a trigger the run can reach matches; only reached triggers are compiled.
fn reachable(program: &Program, matches: impl Fn(&Op) -> bool) -> bool {
    program.triggers.iter().filter_map(|trigger| trigger.body.as_ref()).any(|body| body.effects.iter().any(|effect| matches(&effect.op)))
}

// `v2Tokenize` counts with the counter, and so do the system prompts at the end of every invocation that sets one.
fn counts(op: &Op) -> bool { matches!(op, Op::Tokenize { .. } | Op::SystemPrompt { .. }) }

// The record writes a Lua call returns: `setName`, `setDescription`, `setCharacterFirstMessage`,
// `setBackgroundEmbedding` and `upsertLocalLoreBook`.
fn lua_record(effect: &Effect) -> bool {
    match effect {
        Effect::CharacterField { field, .. } => ["name", "desc", "firstMessage", "backgroundHTML"].iter().any(|name| field.equals_ascii(name.as_bytes())),
        Effect::ChatField { field, .. } => field.equals_ascii(b"localLore"),
        _ => false,
    }
}

// The lorebook, character, persona and global-note effects.
fn records(op: &Op) -> bool {
    matches!(op, Op::ModifyLore { .. } | Op::GetLore { .. } | Op::LoreCount { .. } | Op::LoreEntry { .. } | Op::SetLoreActivation { .. }
        | Op::LoreIndexOf { .. } | Op::AllLore { .. } | Op::LoreByName { .. } | Op::LoreByIndex { .. } | Op::CreateLore { .. }
        | Op::ModifyLoreAt { .. } | Op::DeleteLoreAt { .. } | Op::SetLoreAlwaysActive { .. } | Op::GetDesc { .. } | Op::SetDesc { .. }
        | Op::GetPersona { .. } | Op::SetPersona { .. } | Op::GetGlobalNote { .. } | Op::SetGlobalNote { .. })
}

// Every decline the records and the run's dependencies decide before the first effect; `None` when no trigger is
// stored, where `runTrigger` returns null.
fn admission(input: &TriggerInput, request: &TriggerRequest, dependencies: Dependencies, buffered_output: bool, budget: &Budget)
    -> Result<Option<Admitted>, StageError> {
    let Some(Compiled { mode, display, program, top }) = compile(input, request, budget)? else { return Ok(None) };
    let reaches = |matches: fn(&Op) -> bool| reachable(&program, matches);
    if !dependencies.records {
        let write = program.triggers.iter().filter_map(|trigger| trigger.body.as_ref())
            .flat_map(|body| &body.effects).find_map(|effect| effect.op.record_write());
        if let Some(name) = write { return Err(StageError::Unsupported(Cow::Borrowed(name))); }
    }
    if buffered_output && mode != "output" { return Err(unsupported("trigger-buffered-output")); }
    if reaches(|op| matches!(op, Op::Lua { .. })) {
        if !dependencies.lua { return Err(unsupported("trigger-effect-triggerlua")); }
        if !dependencies.stop_sending && !buffered_output { return Err(unsupported("trigger-stop-sending")); }
    }
    if let Some(name) = dependencies.tokenizer {
        if reaches(counts) { return Err(StageError::Unsupported(Cow::Borrowed(name))); }
    }
    if !dependencies.similarity {
        if reaches(|op| matches!(op, Op::CheckSimilarity { legacy: false, .. })) { return Err(unsupported("trigger-effect-v2CheckSimilarity")); }
        if reaches(|op| matches!(op, Op::CheckSimilarity { legacy: true, .. })) { return Err(unsupported("trigger-effect-checkSimilarity")); }
    }
    // Only a low-level trigger compiles these; without low-level access each is a no-op.
    if !dependencies.llm {
        if reaches(|op| matches!(op, Op::RunLlm { legacy: false, .. })) { return Err(unsupported("trigger-effect-v2RunLLM")); }
        if reaches(|op| matches!(op, Op::RunLlm { legacy: true, .. })) { return Err(unsupported("trigger-effect-runLLM")); }
    }
    if !dependencies.stop_sending && !buffered_output && reaches(|op| matches!(op, Op::StopSending)) { return Err(unsupported("trigger-stop-sending")); }
    if !dependencies.send_ai_prompt && reaches(|op| matches!(op, Op::SendAiPrompt)) { return Err(unsupported("trigger-send-ai-prompt")); }
    if !dependencies.page {
        let found = program.triggers.iter().filter_map(|trigger| trigger.body.as_ref())
            .flat_map(|body| body.effects.iter()).find_map(|effect| page_call(&effect.op));
        if let Some(name) = found { return Err(unsupported(name)); }
    }
    let mut vars = Variables::new(&input.scriptstate, &input.default_variables, &input.template_default_variables, budget)?;
    if display { vars.display(request.temp_vars.as_ref(), budget)?; }
    if input.transient_display {
        vars.snapshot(&input.scriptstate, &input.default_variables, &input.template_default_variables, budget)?;
    }
    let chat = Chat::new(input, &mut vars, budget)?;
    Ok(Some(Admitted { mode, display, program, top, vars, chat }))
}

/// The admission of `runTrigger(char, mode, arg)` over `input` without running it: the `StageError::Unsupported` that
/// [`TriggerRunner::run`] would return before its first effect or host request with `dependencies`, or `Ok` when it
/// would start. Every trigger the request can reach is compiled, through `v2RunTrigger` and module triggers included.
/// A decline the run meets while running, such as a CBS result the stage cannot reproduce, is not among them.
pub fn admit(input: &TriggerInput, request: &TriggerRequest, dependencies: Dependencies, budget: &Budget) -> Result<(), StageError> {
    admission(input, request, dependencies, false, budget).map(|_| ())
}

/// The model calls in the reachable program, including nested triggers. The owner screens each requested
/// mode and streaming setting before the first effect.
pub fn visit_llm_requests(input: &TriggerInput, request: &TriggerRequest, budget: &Budget,
    mut visit: impl FnMut(&Text, bool) -> Result<(), StageError>) -> Result<(), StageError> {
    let Some(compiled) = compile(input, request, budget)? else { return Ok(()) };
    for effect in compiled.program.triggers.iter().filter_map(|trigger| trigger.body.as_ref()).flat_map(|body| &body.effects) {
        if let Op::RunLlm { model, streaming, .. } = &effect.op { visit(model, *streaming)?; }
    }
    Ok(())
}

/// Screens the output program before the buffered Send owner issues any request, with what that owner answers. It has
/// nothing left to stop. Returns whether a reachable dialog or image needs the page.
pub fn admit_buffered_output(input: &TriggerInput, request: &TriggerRequest, dependencies: Dependencies, budget: &Budget)
    -> Result<bool, StageError> {
    let admitted = admission(input, request, Dependencies { stop_sending: false, ..dependencies }, true, budget)?;
    Ok(admitted.is_some_and(|admitted| reachable(&admitted.program, |op| page_call(op).is_some())))
}

/// Whether `runTrigger(char, mode, arg)` over `input` can count tokens: a trigger it can reach, through `v2RunTrigger`
/// and module triggers included, has a `v2Tokenize` or sets a system prompt, which TS counts at the end of the
/// invocation. It reads the program [`admit`] compiles, so an owner that counts only approximately in admission can
/// count exactly when the run would branch on a count. `Ok(false)` when no trigger is stored; an error is a decline
/// admission gives from the request and the stored triggers alone.
pub fn reaches_counts(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    Ok(compile(input, request, budget)?.is_some_and(|compiled| reachable(&compiled.program, counts)))
}

/// Lua names the host screens before running a trigger. Only a leading effect supplies an edit listener.
pub enum LuaSource {
    Script { code: Text, low_level: bool, first: bool },
    Manual(Text),
}

/// Visit reachable scripts in card and module order, including named calls into their global environment.
pub fn lua_sources(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<Vec<LuaSource>, StageError> {
    let Some(compiled) = compile(input, request, budget)? else { return Ok(Vec::new()) };
    let mut sources = Vec::new();
    let mut any = false;
    for effect in compiled.program.triggers.iter().filter_map(|trigger| trigger.body.as_ref()).flat_map(|body| &body.effects) {
        if let Op::RunTrigger { entry, .. } = &effect.op {
            sources.push(LuaSource::Manual(entry.copy(budget)?));
            continue;
        }
        for target in effect.op.calls(budget)? {
            match target {
                Selector::Name(name) => sources.push(LuaSource::Manual(name)),
                _ => any = true,
            }
        }
    }
    if any {
        for name in compiled.program.triggers.iter().filter_map(|trigger| trigger.comment.as_ref()) {
            sources.push(LuaSource::Manual(name.copy(budget)?));
        }
    }
    for trigger in compiled.program.triggers {
        let Some(body) = trigger.body else { continue };
        for (index, effect) in body.effects.into_iter().enumerate() {
            if let Op::Lua { code } = effect.op {
                sources.push(LuaSource::Script { code, low_level: trigger.low_level, first: index == 0 });
            }
        }
    }
    Ok(sources)
}

/// The record fields a run of `request` can write, as its [`Effect::CharacterValue`] names them and `personaPrompt` for
/// the selected persona's [`Effect::PersonaPrompt`], in the order the program first names each.
pub fn record_writes(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<Vec<&'static str>, StageError> {
    let Some(compiled) = compile(input, request, budget)? else { return Ok(Vec::new()) };
    let mut fields = Vec::new();
    for effect in compiled.program.triggers.iter().filter_map(|trigger| trigger.body.as_ref()).flat_map(|body| &body.effects) {
        let field = match &effect.op {
            Op::ModifyLore { .. } | Op::SetLoreActivation { .. } | Op::CreateLore { .. } | Op::ModifyLoreAt { .. }
                | Op::DeleteLoreAt { .. } | Op::SetLoreAlwaysActive { .. } => "globalLore",
            Op::SetDesc { .. } => "desc",
            Op::SetGlobalNote { .. } => "replaceGlobalNote",
            Op::SetPersona { .. } => "personaPrompt",
            _ => continue,
        };
        if !fields.contains(&field) { fields.push(field); }
    }
    Ok(fields)
}

/// The decline of an effect that makes a [`HostRequest::Page`] when the owner does not answer one.
fn page_call(op: &Op) -> Option<&'static str> {
    match op {
        Op::ShowAlert { alert: Some(_), .. } => Some("trigger-effect-showAlert"),
        Op::Image { v2: true, .. } => Some("trigger-effect-v2ImgGen"),
        Op::Image { v2: false, .. } => Some("trigger-effect-runImgGen"),
        Op::Notice { .. } => Some("trigger-effect-v2ShowAlert"),
        // Commands that only the run can read may show anything.
        Op::Command { stored, reason, .. } if stored.as_ref().is_none_or(|commands| commands.iter().any(|command| command.kind.needs_page())) => Some(*reason),
        Op::AlertInput { .. } => Some("trigger-effect-v2GetAlertInput"),
        Op::AlertSelect { .. } => Some("trigger-effect-v2GetAlertSelect"),
        _ => None,
    }
}

/// Whether `runTrigger(char, mode, arg)` over `input` can show a dialog or generate an image: a trigger it can reach, through `v2RunTrigger`
/// and module triggers included, has a page effect, so its owner has to serve [`HostRequest::Page`]. `Ok(false)` when
/// no trigger is stored; an error is a decline admission gives from the request and the stored triggers alone.
pub fn reaches_page_calls(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    Ok(compile(input, request, budget)?.is_some_and(|compiled| reachable(&compiled.program, |op| page_call(op).is_some())))
}

/// Whether [`TriggerRun::take_sends`] can hold something after `runTrigger(char, mode, arg)` over `input`. A command text
/// that only the run can read counts.
pub fn reaches_sends(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    let sends = |op: &Op| matches!(op, Op::Command { stored, .. }
        if stored.as_ref().is_none_or(|commands| commands.iter().any(|command| command.kind == CommandKind::MultiSend)));
    Ok(compile(input, request, budget)?.is_some_and(|compiled| sends_apart(compiled.mode) && reachable(&compiled.program, sends)))
}

/// Whether `runTrigger(char, mode, arg)` over `input` can reach a `checkSimilarity` or `v2CheckSimilarity`, so that its
/// owner has to hold a search.
pub fn reaches_similarity(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    Ok(compile(input, request, budget)?.is_some_and(|compiled| reachable(&compiled.program, |op| matches!(op, Op::CheckSimilarity { .. }))))
}

/// The modes that run before a generation begins, where `/multisend` starts one for each message.
fn sends_apart(mode: &str) -> bool { matches!(mode, "manual" | "input") }

/// Whether `runTrigger(char, mode, arg)` over `input` can reach a `v2Tokenize`, whose count the run stores, as
/// [`reaches_counts`] reads the program; the system prompts it also counts are left out. `Ok(false)` when no trigger
/// is stored.
pub fn reaches_tokenize(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    Ok(compile(input, request, budget)?.is_some_and(|compiled| reachable(&compiled.program, |op| matches!(op, Op::Tokenize { .. }))))
}

/// Whether `runTrigger(char, mode, arg)` over `input` can reach a `v2Wait`, during which others change the conversation.
pub fn reaches_wait(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    Ok(compile(input, request, budget)?.is_some_and(|compiled| reachable(&compiled.program, |op| matches!(op, Op::Wait { .. }))))
}

/// Whether `runTrigger(char, mode, arg)` over `input` can reach a loop, which can go on until another writer or Stop ends it.
pub fn reaches_loop(input: &TriggerInput, request: &TriggerRequest, budget: &Budget) -> Result<bool, StageError> {
    Ok(compile(input, request, budget)?.is_some_and(|compiled| reachable(&compiled.program, |op| matches!(op, Op::Loop | Op::LoopTimes { .. }))))
}

impl<P, C, E, R, I> TriggerRunner for TriggerRun<P, C, E, R, I>
where P: ScopedTextProcessor + Calculator, C: TokenCounter, E: PatternEngine, R: Rng, I: MessageIds {
    fn admit(&self, request: &TriggerRequest, budget: &Budget) -> Result<(), StageError> {
        admission(&self.input, request, self.dependencies(), self.buffered_output, budget).map(|_| ())
    }

    /// Before the run, a change another stage made: the run starts from the input with it applied, and the processor
    /// reads it too.
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if !matches!(self.phase, Phase::Ready) { return Err(invalid("trigger-apply")); }
        self.processor.apply(effect, budget)?;
        self.input.apply(effect, budget)
    }

    fn run(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        if !matches!(self.phase, Phase::Ready) { return Err(StageError::Invalid(Cow::Borrowed("trigger-run"))); }
        let result = self.start(request, budget);
        self.settle(result)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        if !matches!(self.phase, Phase::Host { .. }) { return Err(StageError::Invalid(Cow::Borrowed("resume"))); }
        let wait = self.running.as_ref().and_then(|running| running.waiting.as_ref()).map(Waiting::wait);
        let result = match wait {
            Some(Wait::Count) => self.counter.resume(reply, budget).and_then(|step| match step {
                Step::NeedsHost(request) => Ok(Step::NeedsHost(request)),
                Step::Done(count) => self.interpret(Some(Answer::Count(count)), budget),
            }),
            Some(Wait::Llm) => self.interpret(Some(Answer::Llm(reply)), budget),
            Some(Wait::Lua) => self.interpret(Some(Answer::Lua(reply)), budget),
            Some(Wait::Page) => self.interpret(Some(Answer::Page(reply)), budget),
            Some(Wait::Similarity) => {
                let step = match self.similarity.as_mut() {
                    Some(search) => search.resume(reply, budget),
                    None => Err(invalid("trigger-similarity")),
                };
                step.and_then(|step| match step {
                    Step::NeedsHost(request) => Ok(Step::NeedsHost(request)),
                    Step::Done(found) => self.interpret(Some(Answer::Similarity(found)), budget),
                })
            }
            None => self.counter.resume(reply, budget).and_then(|step| match step {
                Step::NeedsHost(request) => Ok(Step::NeedsHost(request)),
                Step::Done(count) => {
                    self.counted(count);
                    self.count(budget)
                }
            }),
        };
        self.settle(result)
    }

    /// TypeScript reads the page after each wait. The effects go on with the run's own copy of the character.
    fn observe(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if !matches!(self.phase, Phase::Host { .. }) { return Err(invalid("trigger-observe")); }
        let pausing = self.pauses_loop();
        let Some(Running { state: Some(state), stored, .. }) = self.running.as_mut() else { return Ok(()) };
        // Each script gets what the run handed over, where this is the later write now, and no other word of a persona.
        if self.buffered_output && (matches!(effect, Effect::PersonaPrompt { .. }) || stored.published.iter().any(|own| same_name(own, effect))) {
            stored.published.push(effect.copy(budget)?);
        }
        match effect {
            Effect::ChatVariable { name, value } => {
                let own = |effect: &Effect| matches!(effect, Effect::ChatVariable { name: own, .. } if own.equals(name));
                if self.effects.writes.iter().any(own) {
                    // The run reads its own value until it stores that over this one, which every other wait has done.
                    if pausing { return Ok(()); }
                    self.effects.writes.take_if(own);
                }
                state.vars.observe(&units(name), copy_value(value, budget)?);
            }
            Effect::Message(edit) => {
                if matches!(edit, MessageEdit::Replace { .. }) { self.effects.writes.set_messages(Vec::new()); }
                else { self.effects.writes.push(effect.copy(budget)?); }
                edit_chat(&mut state.chat, &mut state.vars, edit, budget)?;
            }
            Effect::GlobalVariables { .. } => {}
            Effect::ChatField { field, value } if field.equals_ascii(b"note") => {
                state.chat.note = copy_value(value, budget)?;
                state.chat.author_note_binding = None;
            }
            Effect::ChatField { field, .. } if field.equals_ascii(b"localLore") => {}
            Effect::PersonaPrompt { value } => {
                stored.persona = copy_value(value, budget)?;
                if let Some(selected) = stored.selected.as_mut() { *selected = copy_value(value, budget)?; }
                if stored.bound_elsewhere { return Ok(()); }
            }
            Effect::CharacterField { field, .. } | Effect::CharacterValue { field, .. } => {
                stored.taken.push(field.copy(budget)?);
                let desc = field.equals_ascii(b"desc");
                if desc && stored.commands { stored.command_desc = Some(effect.copy(budget)?); }
                if field.equals_ascii(b"globalLore") { stored.lore_owner = None; }
                if desc || [b"globalLore".as_slice(), b"replaceGlobalNote", b"backgroundHTML"].iter().any(|own| field.equals_ascii(own)) {
                    return Ok(());
                }
            }
            _ => return Err(invalid("trigger-observe")),
        }
        self.processor.apply(effect, budget)
    }

    fn pauses_loop(&self) -> bool {
        matches!(self.running.as_ref().and_then(|running| running.waiting.as_ref()), Some(Waiting::Loop))
    }

    fn held(&self) -> Vec<&Effect> { self.effects.writes.iter().collect() }

    /// Release record writes before the host can interrupt the trigger. Chat variables wait for a dialog,
    /// image or timer, while the local lorebook stays in the chat draft until the trigger ends.
    fn take_effects(&mut self) -> Vec<Effect> {
        match self.phase {
            Phase::Host { .. } if !self.buffered_output => self.effects.writes.take_if(|effect| !matches!(effect, Effect::Message(_))),
            Phase::Host { flush_variables } => {
                if let Some(run) = &mut self.running {
                    run.stored.published.extend(run.stored.publishing.drain(..));
                }
                self.effects.writes.take_if(|effect| output_record(effect)
                    || flush_variables && matches!(effect, Effect::ChatVariable { .. }))
            }
            Phase::Failed => {
                let mut effects = self.effects.writes.take();
                effects.retain(|effect| output_record(effect)
                    || self.keep_failed_variables && !matches!(effect, Effect::Message(_)));
                effects
            }
            Phase::Ready | Phase::Done | Phase::Declined => Vec::new(),
        }
    }
}

fn output_record(effect: &Effect) -> bool {
    matches!(effect, Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. })
}

fn copy_text(text: Option<&Text>, budget: &Budget) -> Result<Option<Text>, StageError> {
    Ok(match text { Some(text) => Some(text.copy(budget)?), None => None })
}

fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// The `requestChatData` arguments besides `formated` that `v2RunLLM` passes.
fn llm_options(streaming: bool, budget: &Budget) -> Result<Value, StageError> {
    let mut options = Value::Object(OwnedVec::new(budget)?);
    options.define(literal("bias", budget)?, Value::Object(OwnedVec::new(budget)?), budget)?;
    options.define(literal("useStreaming", budget)?, Value::Bool(streaming), budget)?;
    options.define(literal("noMultiGen", budget)?, Value::Bool(true), budget)?;
    Ok(options)
}

/// What `v2RunLLM` stores for `requestChatData`'s result: the text of a success, a streamed one as the host collected
/// its last chunk, and `'null'` for a failure or a multiline result, one pair included. A thrown request throws.
fn llm_text(reply: HostReply, budget: &Budget) -> Result<Text, StageError> {
    match reply {
        HostReply::Llm(Ok(output)) if matches!(output.shape, OutputShape::Multiline(_)) => Ok(literal("null", budget)?),
        HostReply::Llm(Ok(mut output)) if output.texts.len() == 1 => Ok(output.texts.pop().expect("one text")),
        HostReply::Llm(Err(_)) => Ok(literal("null", budget)?),
        reply => thrown(reply),
    }
}

/// What `runLLM` stores: the text of a success, otherwise `'Error: ' + result.result`, where a stream is the
/// `ReadableStream` as `String` names it and the multiline pairs read as `Array.prototype.toString` joins them. A
/// failure's text is its `sdk_message`, which the owner sets to the `result` TS shows.
fn legacy_llm_text(reply: HostReply, budget: &Budget) -> Result<Text, StageError> {
    let error = |result: &[u16]| -> Result<Text, StageError> {
        let mut text = literal("Error: ", budget)?;
        text.append(&Text::from_units(result, budget)?)?;
        Ok(text)
    };
    match reply {
        HostReply::Llm(Ok(mut output)) => match &output.shape {
            OutputShape::Text if output.texts.len() == 1 => Ok(output.texts.pop().expect("one text")),
            OutputShape::Streamed if output.texts.len() == 1 => error(&"[object ReadableStream]".encode_utf16().collect::<Vec<_>>()),
            OutputShape::Multiline(roles) if roles.len() == output.texts.len() => {
                let mut pairs = Vec::new();
                for (index, (role, text)) in roles.iter().zip(&output.texts).enumerate() {
                    budget.work(text.len_units().saturating_add(6))?;
                    if index != 0 { pairs.push(0x2C); }
                    pairs.extend(if *role == MessageRole::User { "user" } else { "char" }.encode_utf16());
                    pairs.push(0x2C);
                    pairs.extend(text.units());
                }
                error(&pairs)
            }
            _ => Err(invalid("trigger-llm-reply")),
        },
        HostReply::Llm(Err(failure)) => match failure.sdk_message {
            Some(message) => error(&message.units().collect::<Vec<_>>()),
            None => Err(invalid("trigger-llm-failure-text")),
        },
        reply => thrown(reply),
    }
}

/// The delay `setTimeout` waits for `milliseconds`: the WebIDL `long` conversion (`NaN` and infinities are 0, the
/// integer part wraps to a signed 32-bit value), then a negative delay is 0.
fn timer_delay(milliseconds: f64) -> u32 {
    if !milliseconds.is_finite() { return 0; }
    let wrapped = milliseconds.trunc().rem_euclid(4_294_967_296.0);
    if wrapped >= 2_147_483_648.0 { 0 } else { wrapped as u32 }
}

/// A request that threw, was cancelled or that the host does not serve.
fn thrown<T>(reply: HostReply) -> Result<T, StageError> {
    match reply {
        HostReply::Failed { message } => Err(StageError::Host(message.units().collect())),
        HostReply::Cancelled => Err(StageError::Cancelled),
        HostReply::Unsupported(name) => Err(StageError::Unsupported(name)),
        _ => Err(invalid("trigger-llm-reply")),
    }
}

// Conversation state.

/// `role` read as text, empty for a nullish one, and `data` as written: a trigger can store any variable value there.
struct Message { role: Text, data: Var, id: Option<Text>, writable: bool }

/// A stored message row: one that is not an object reads as one without fields, `role` reads as text and `data` keeps
/// its stored form, undefined when it is missing.
fn message(row: &Value, vars: &mut Variables, budget: &Budget) -> Result<Message, StageError> {
    budget.work(1)?;
    let role = match row.get(b"role", budget)? {
        Some(role) => role.stored_text(budget)?,
        None => None,
    };
    let role = match role { Some(role) => role, None => literal("", budget)? };
    let data = match row.get(b"data", budget)? { Some(data) => copy_value(data, budget)?, None => Value::Undefined };
    let id = match row.get(b"chatId", budget)? { Some(Value::Text(id)) => Some(id.copy(budget)?), _ => None };
    Ok(Message { role, data: vars.fresh(data), id, writable: row.object().is_some() })
}

struct Chat { messages: Vec<Message>, history_start: usize, note: Value, author_note_binding: Option<risunest_records::author_note::Binding> }

impl Chat {
    fn total(&self) -> usize { self.history_start + self.messages.len() }

    fn index(&self, absolute: f64) -> Option<usize> {
        window_index(absolute, self.history_start, self.messages.len())
    }

    fn keep(&mut self, range: std::ops::Range<usize>) {
        self.messages.truncate(range.end);
        self.messages.drain(..range.start);
    }

    // A stored array or object is the same reference on every read.
    fn new(input: &TriggerInput, vars: &mut Variables, budget: &Budget) -> Result<Self, StageError> {
        // A `message` that is not an array reads as an empty list.
        let mut messages = Vec::new();
        for row in input.messages.stored_list() { messages.push(message(row, vars, budget)?); }
        Ok(Self { messages, history_start: input.history_start, note: copy_value(&input.note, budget)?,
            author_note_binding: input.author_note_binding.as_ref().map(|binding| binding.copy(budget)).transpose()? })
    }
}

// Interpretation.

struct Frame {
    locals: Locals, indent: u32, recursive: u32, stop: bool, send_ai: bool, records: Records,
    /// The commands left when a dialog suspended this effect.
    pipeline: Option<Pipeline>,
}

/// A running command text: its commands, the next one and what it is piped.
struct Pipeline { commands: Vec<Command>, next: usize, pipe: Text }

/// An invocation's `char`, the structured clone `runTrigger` makes of its caller's (`cloneTriggerCharacter`,
/// `src/ts/process/triggers.ts:1089-1098`, `:1197-1199`). Commands also need the invocation's description to restore
/// after parsing their arguments against the stored character, and a Lua call writes the description of its caller's copy.
struct Records {
    lore: Value,
    desc: Value,
    note: Value,
    /// Tells the invocations apart for [`Stored::lore_owner`].
    id: u64,
    /// The invocation wrote `desc`, which its CBS read from then on.
    wrote_desc: bool,
    /// The same of `globalLore`.
    wrote_lore: bool,
}

impl Records {
    fn new(input: &TriggerInput, copy: bool, copy_desc: bool, budget: &Budget) -> Result<Self, StageError> {
        let desc = if copy || copy_desc { copy_value(&input.desc, budget)? } else { Value::Undefined };
        if !copy { return Ok(Self { lore: Value::Undefined, desc, note: Value::Undefined, id: 0, wrote_desc: false, wrote_lore: false }); }
        Ok(Self { lore: copy_value(&input.global_lore, budget)?, desc,
            note: copy_value(&input.replace_global_note, budget)?, id: 0, wrote_desc: false, wrote_lore: false })
    }

    /// The copy a called trigger starts from.
    fn called(&self, id: u64, budget: &Budget) -> Result<Self, StageError> {
        Ok(Self { lore: copy_value(&self.lore, budget)?, desc: copy_value(&self.desc, budget)?, note: copy_value(&self.note, budget)?,
            id, wrote_desc: false, wrote_lore: false })
    }
}

/// What the record effects read and write outside the invocations' copies: `db.personaPrompt`, the selected persona's
/// prompt and which invocation's `globalLore` array the stored character holds.
struct Stored {
    persona: Value,
    selected: Option<Value>,
    bound_elsewhere: bool,
    /// The stored character holds the array of this invocation's last lorebook write itself, so a later change of that
    /// array in place reaches it without a write, as a `v2ModifyLorebookByIndex` that throws partway does.
    lore_owner: Option<u64>,
    commands: bool,
    /// A live description that can differ from the trigger's clone, even after the owner drains effects.
    command_desc: Option<Effect>,
    /// The output Lua host uses a fixed base. Keep the records drained by the owner in later Lua views.
    published: Writes,
    publishing: Vec<Effect>,
    invocations: u64,
    /// The selections the `/trigger` commands made.
    named: Vec<Selector>,
    /// The character fields other writers changed during the last host call.
    taken: Vec<Text>,
}

impl Stored {
    fn new(input: &TriggerInput, commands: bool, budget: &Budget) -> Result<Self, StageError> {
        let selected = match &input.selected_persona { Some(prompt) => Some(copy_value(prompt, budget)?), None => None };
        Ok(Self { persona: copy_value(&input.persona_prompt, budget)?, selected, bound_elsewhere: input.persona_bound_elsewhere,
            lore_owner: None, commands, command_desc: None, published: Writes::default(), publishing: Vec::new(), invocations: 0, named: Vec::new(), taken: Vec::new() })
    }
}

struct Invoked { stop: bool, send_ai: bool }

/// The trigger an invocation is running, whose body is its invocation's `trigger`: its effect index and its
/// `v2LoopNTimes` counters by header index.
struct Active {
    low_level: bool,
    index: i64,
    counts: HashMap<usize, f64>,
    /// The rounds of loops since the last pause.
    rounds: u32,
}

/// The selection an invocation runs: the run's own, the target of the `v2RunTrigger` at `effect` of `trigger`, or the
/// one of [`Stored::named`] a command chose.
#[derive(Debug, Clone, Copy)]
enum Target { Top, Call { trigger: usize, effect: usize }, Command(usize) }

/// What the last effect calls.
enum Called { Effect, Command(Selector) }

fn selector<'a>(program: &'a Program, top: &'a Selector, named: &'a [Selector], target: Target) -> Result<&'a Selector, StageError> {
    let (trigger, effect) = match target {
        Target::Top => return Ok(top),
        Target::Command(at) => return named.get(at).ok_or_else(|| invalid("trigger-stack")),
        Target::Call { trigger, effect } => (trigger, effect),
    };
    let body = program.triggers.get(trigger).and_then(|trigger| trigger.body.as_ref());
    match body.and_then(|body| body.effects.get(effect)).map(|effect| &effect.op) {
        Some(Op::RunTrigger { target, .. }) => Ok(target),
        _ => Err(invalid("trigger-stack")),
    }
}

/// One `runTrigger` call: the top-level run, or a nested manual run of `v2RunTrigger` or `/trigger`. The command drops
/// what its run returns, so `caller_system` keeps the system prompts of the run around it.
struct Invocation { target: Target, frame: Frame, trigger: usize, active: Option<Active>, caller_system: Option<[Text; 3]> }

impl Invocation {
    fn new(target: Target, recursive: u32, stop: bool, records: Records) -> Self {
        let frame = Frame { locals: Locals::default(), indent: 0, recursive, stop, send_ai: false, records, pipeline: None };
        Self { target, frame, trigger: 0, active: None, caller_system: None }
    }
}

/// How a call of the interpreter ends: the run's effects are done, or an effect waits for the host.
enum Flow { Done(Invoked), Waiting { waiting: Waiting, request: HostRequest } }

struct Interp<'a, P, C, E, R, I> {
    program: &'a Program,
    top: &'a Selector,
    /// The run's event and its request's `manualName`, which the run's own Lua effects pass on.
    mode: &'static str,
    manual_name: Option<&'a Text>,
    input: &'a TriggerInput,
    chat: Chat,
    vars: Variables,
    /// `additonalSysPrompt.start`, `.historyend` and `.promptend`, shared by every invocation.
    system: [Text; 3],
    effects: &'a mut Pending,
    processor: &'a mut P,
    counter: &'a mut C,
    similarity: Option<&'a mut (dyn SimilaritySearch + Send + 'static)>,
    patterns: &'a mut E,
    rng: &'a mut R,
    ids: &'a mut I,
    console: &'a mut Vec<Value>,
    refreshes: &'a mut Vec<Option<Value>>,
    sends: &'a mut Vec<Text>,
    rejected: &'a mut Option<(Text, Text)>,
    stop: Option<&'a AtomicBool>,
    /// `CurrentTriggerIdStore` during the run.
    current_id: Option<Text>,
    queue: Vec<Text>,
    budget: &'a Budget,
    buffered_output: bool,
    record_writes: bool,
    loop_pauses: bool,
    called: Option<Called>,
    /// The trigger the running effect belongs to, by its index in the program, and the invocation running it.
    site: Option<(usize, Target)>,
    /// The effect that waits for the host and its request.
    waiting: Option<(Waiting, HostRequest)>,
    /// A display run's `arg.displayData`; None outside one.
    shown: Option<Var>,
    /// The invocation returned from `runTrigger` before its end.
    returned: bool,
    stored: &'a mut Stored,
}

/// `getVar(key)`: a local of the invocation, else the access read.
fn read_var(vars: &Variables, frame: &Frame, key: &Text, budget: &Budget) -> Result<Var, StageError> {
    let key = units(key);
    if let Some(local) = frame.locals.get(&key, frame.indent, budget)? { return Ok(local.copy(budget)?); }
    vars.get(&key, budget)
}

/// `setVar(key, value)`: a local of the invocation at `currentIndent`, else the access write, emitted when it changes.
/// A display run writes only its `tempVars`, a local included (`:1405-1412`).
fn write_var(vars: &mut Variables, frame: &mut Frame, effects: &mut Pending, key: &Text, value: Var, budget: &Budget)
    -> Result<(), StageError> {
    if vars.is_display() {
        vars.set_temp(key, value, budget)?;
        return Ok(());
    }
    let units = units(key);
    if frame.locals.get(&units, frame.indent, budget)?.is_some() {
        frame.locals.set(&units, value, frame.indent, budget)?;
        return Ok(());
    }
    write_chat_var(vars, effects, key, &units, value, budget)
}

fn write_chat_var(vars: &mut Variables, effects: &mut Pending, key: &Text, units: &[u16], value: Var, budget: &Budget)
    -> Result<(), StageError> {
    let effect = copy_value(&value.value, budget)?;
    if vars.set(units, value, budget)? { effects.record(Effect::ChatVariable { name: key.copy(budget)?, value: effect }); }
    Ok(())
}

/// The name a variable call without an argument uses.
fn variable_name(key: Option<&Text>, budget: &Budget) -> Result<Text, StageError> {
    Ok(match key { Some(key) => key.copy(budget)?, None => literal("undefined", budget)? })
}

/// The trigger variables CBS reads and writes (`operationGetChatVar`, `:1338-1341`).
struct Scope<'s> { vars: &'s mut Variables, frame: &'s mut Frame, effects: &'s mut Pending }

impl TextVariables for Scope<'_> {
    // The CBS processor reads through `get_value`, which keeps a value as written. A processor that reads only
    // strings cannot apply the CBS rules to anything else.
    fn get(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Text, StageError> {
        Ok(self.get_value(key, budget)?.to_text(budget)?)
    }
    fn get_value(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Value, StageError> {
        Ok(read_var(self.vars, self.frame, &variable_name(key, budget)?, budget)?.value)
    }
    fn set(&mut self, key: Option<&Text>, value: Option<&Text>, budget: &Budget) -> Result<(), StageError> {
        let value = value.map_or(Ok(Value::Undefined), |value| value.copy(budget).map(Value::Text))?;
        write_var(self.vars, self.frame, self.effects, &variable_name(key, budget)?, Var { value, id: 0 }, budget)
    }
}

/// Display CBS and command arguments read the conversation without trigger locals or `tempVars`
/// (`:1287-1302`, `:1435-1438`, `command.ts:131-140`). Trigger CBS never runs `setvar`
/// (`runVar` is off), so nothing writes through it.
struct ConversationScope<'s> { vars: &'s Variables }

impl TextVariables for ConversationScope<'_> {
    fn get(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Text, StageError> {
        Ok(self.get_value(key, budget)?.to_text(budget)?)
    }
    fn get_value(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Value, StageError> {
        Ok(self.vars.get_conversation(&units(&variable_name(key, budget)?), budget)?.value)
    }
    fn set(&mut self, _key: Option<&Text>, _value: Option<&Text>, _budget: &Budget) -> Result<(), StageError> {
        Err(invalid("trigger-display-cbs-write"))
    }
}

/// A Lua chat edit on the messages the run reads, by the rule its [`MessageEdit`] variant names.
fn edit_chat(chat: &mut Chat, vars: &mut Variables, edit: &MessageEdit, budget: &Budget) -> Result<(), StageError> {
    let length = chat.messages.len();
    let history_start = chat.history_start;
    budget.work(length.saturating_add(1))?;
    let role = |role: &MessageRole| literal(match role { MessageRole::User => "user", MessageRole::Char => "char" }, budget);
    match edit {
        MessageEdit::SetData { index, data } => {
            let row = window_at_index(*index, history_start, length).and_then(|at| chat.messages.get_mut(at));
            let Some(row) = row.filter(|row| row.writable) else { return Ok(()) };
            row.data = vars.fresh(copy_value(data, budget)?);
        }
        MessageEdit::SetRole { index, role: to } => {
            let row = window_at_index(*index, history_start, length).and_then(|at| chat.messages.get_mut(at));
            let Some(row) = row.filter(|row| row.writable) else { return Ok(()) };
            row.role = role(to)?;
        }
        MessageEdit::Cut { start, end } => {
            chat.keep(window_slice(*start, *end, history_start, length));
        }
        MessageEdit::Remove { index } => {
            if let Some(at) = window_splice_index(*index, history_start, length).filter(|&at| at < length) {
                chat.messages.remove(at);
            }
        }
        MessageEdit::Append { role: by, data, chat_id } => {
            let data = copy_value(data, budget)?;
            let message = Message { role: role(by)?, data: vars.fresh(data), id: Some(chat_id.copy(budget)?), writable: true };
            chat.messages.push(message);
        }
        MessageEdit::Insert { index, role: by, data, chat_id } => {
            let Some(at) = window_splice_index(*index, history_start, length) else { return Ok(()) };
            let data = copy_value(data, budget)?;
            let message = Message { role: role(by)?, data: vars.fresh(data), id: Some(chat_id.copy(budget)?), writable: true };
            chat.messages.insert(at, message);
        }
        MessageEdit::Replace { messages: rows } => {
            // An assigned value that is not an array reads as an empty list, as a stored one does.
            let mut messages = Vec::with_capacity(rows.stored_list().len());
            for row in rows.stored_list() { messages.push(message(row, vars, budget)?); }
            chat.messages = messages;
        }
        _ => return Err(unsupported("trigger-lua-effect")),
    }
    Ok(())
}

/// `JSON.parse` in a `try`: `Ok(None)` is the caught `SyntaxError` or `TypeError`.
type Caught<T> = Result<Option<T>, StageError>;

fn number_key(value: f64, budget: &Budget) -> Result<Vec<u16>, StageError> { Ok(units(&number_to_text(value, budget)?)) }

/// The `TypeError` TS throws, such as a string method called on another value.
fn type_error(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// `String(value)`, the conversion every implicit string coercion here makes.
fn string_of(value: Var, budget: &Budget) -> Result<Text, StageError> {
    match value.value {
        Value::Text(text) => Ok(text),
        other => Ok(other.to_text(budget)?),
    }
}

/// A `try` around part of an effect: `None` where TS throws the `TypeError` or `SyntaxError` its `catch` handles.
fn caught<T>(result: Result<T, StageError>) -> Caught<T> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(StageError::Invalid(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A `try` that ends in `setVar(risuChatParser(outputVar), value)`: what throws while it reads its arguments is `Before`.
fn before(result: Result<Tried<Var>, StageError>) -> Result<Tried<Var>, StageError> { Ok(caught(result)?.unwrap_or(Tried::Before)) }

/// The string conversion inside a `try`: `None` where it throws.
fn caught_string(value: Var, budget: &Budget) -> Caught<Text> { caught(string_of(value, budget)) }

/// The receiver of a string method: any other value has no such method.
fn receiver(value: Var) -> Result<Text, StageError> {
    match value.value {
        Value::Text(text) => Ok(text),
        _ => Err(type_error("trigger-string-method")),
    }
}

/// `JSON.parse(value)`, which parses the string of the value, in a `try`.
fn parse_value(value: Var, budget: &Budget) -> Caught<Value> {
    let Some(text) = caught_string(value, budget)? else { return Ok(None) };
    Ok(parse(&text, budget)?)
}

/// `left + right`: two strings after `ToPrimitive` when either is a string, else the sum of their numbers.
fn add(left: Var, right: Var, budget: &Budget) -> Result<Var, StageError> {
    let primitive = |value: Value| -> Result<Value, Error> {
        if value.is_object() { Ok(Value::Text(value.to_text(budget)?)) } else { Ok(value) }
    };
    let (left, right) = (primitive(left.value)?, primitive(right.value)?);
    if matches!(left, Value::Text(_)) || matches!(right, Value::Text(_)) {
        return Ok(Var::text(concat(&left.to_text(budget)?, &right.to_text(budget)?, budget)?));
    }
    Ok(Var { value: Value::Number(number_of(&left, budget)? + number_of(&right, budget)?), id: 0 })
}

/// What the `try` of `setVar(risuChatParser(outputVar), value)` stores: `Before` when it threw before that call,
/// `After` when evaluating `value` threw once the output name was parsed. Either way the `catch` stores its fallback.
enum Tried<T> { Value(T), Before, After }

impl<'a, P, C, E, R, I> Interp<'a, P, C, E, R, I>
where P: ScopedTextProcessor + Calculator, C: TokenCounter, E: PatternEngine, R: Rng, I: MessageIds {
    fn sync(&mut self) -> Result<(), StageError> {
        let Pending { writes, unread } = &mut *self.effects;
        for &at in unread.iter() { self.processor.apply(&writes[at], self.budget)?; }
        unread.clear();
        Ok(())
    }

    /// Feeds `effect` to the processor before recording it, so an effect the processor refuses leaves nothing behind.
    fn emit(&mut self, effect: Effect) -> Result<(), StageError> {
        self.sync()?;
        self.processor.apply(&effect, self.budget)?;
        self.effects.writes.push(effect);
        Ok(())
    }

    /// Feeds the processor the fields of `records` that `nested` wrote, which its CBS reads, without recording a write.
    fn read_records(&mut self, records: &Records, nested: &Records) -> Result<(), StageError> {
        self.sync()?;
        let budget = self.budget;
        for (wrote, field, value) in [(nested.wrote_desc, "desc", &records.desc), (nested.wrote_lore, "globalLore", &records.lore)] {
            if !wrote { continue; }
            let effect = Effect::CharacterValue { field: literal(field, budget)?, value: copy_value(value, budget)? };
            self.processor.apply(&effect, budget)?;
        }
        Ok(())
    }

    /// Writes `desc` to the invocation's copy of the character and to the stored character, by `effect`.
    fn store_desc(&mut self, frame: &mut Frame, desc: Value, effect: Effect) -> Result<(), StageError> {
        frame.records.desc = desc;
        frame.records.wrote_desc = true;
        // A nested invocation changes the stored description but leaves its caller's clone alone.
        self.stored.command_desc = if self.stored.commands && frame.records.id != 0 { Some(effect.copy(self.budget)?) } else { None };
        self.emit(effect)
    }

    /// `owner.character.globalLore = char.globalLore` and `setCharacterByIndex`: the stored character holds the
    /// invocation's array from then on.
    fn store_lore(&mut self, frame: &mut Frame) -> Result<(), StageError> {
        let value = copy_value(&frame.records.lore, self.budget)?;
        frame.records.wrote_lore = true;
        self.stored.lore_owner = Some(frame.records.id);
        self.emit(Effect::CharacterValue { field: literal("globalLore", self.budget)?, value })
    }

    /// The lorebook, character, persona and global-note effects over the invocation's copy of the character
    /// (`src/ts/process/triggers.ts:2208-2262`, `:2344-2382`, `:2698-2837`). The lorebook effects first set
    /// `char.globalLore ?? []`, read `[0]`, `[1]` and `[2]` of an entry whatever its shape, and throw where TS does; a
    /// `globalLore` that is no array throws in every one of them. A write is an [`Effect::CharacterValue`] of the whole
    /// field or an [`Effect::PersonaPrompt`].
    fn record(&mut self, frame: &mut Frame, op: &Op) -> Result<(), StageError> {
        let budget = self.budget;
        let one = [u16::from(b'1')];
        match op {
            Op::ModifyLore { target, value } => {
                let target = self.src(frame, target)?;
                let value = self.src(frame, value)?;
                let lore = lore(&mut frame.records, budget)?;
                if let Some(at) = find_lore(lore.as_slice(), &target.value, budget)? {
                    set_entry(&mut lore.as_mut_slice()[at], "1", value.value, budget)?;
                }
                self.store_lore(frame)?;
            }
            Op::GetLore { target, output } => {
                let target = self.src(frame, target)?;
                let lore = lore(&mut frame.records, budget)?;
                let value = match find_lore(lore.as_slice(), &target.value, budget)? {
                    // `char.globalLore[index][1]` as it is, `undefined` included.
                    Some(at) => match property(&lore.as_slice()[at], &one, budget)? {
                        Property::Value(value) => self.vars.fresh(copy_value(value, budget)?),
                        Property::Unit(unit) => Var::text(text(&[unit], budget)?),
                        _ => Var { value: Value::Undefined, id: 0 },
                    },
                    None => Var::text(literal("null", budget)?),
                };
                self.output(frame, output, value)?;
            }
            Op::LoreCount { output } => {
                let count = count_text(lore(&mut frame.records, budget)?.as_slice().len(), budget)?;
                self.output_text(frame, output, count)?;
            }
            Op::LoreEntry { index, output } => {
                let mut at = self.number(frame, index)?;
                if at.is_nan() { at = 0.0; }
                let lore = lore(&mut frame.records, budget)?;
                // `char.globalLore[index]?.[1] ?? 'null'`.
                let value = match number_index(at).and_then(|at| lore.as_slice().get(at)) {
                    Some(entry) if !matches!(entry, Value::Null | Value::Undefined) => match self.property_value(property(entry, &one, budget)?)? {
                        Tried::Value(value) => value,
                        _ => return Err(invalid("trigger-lorebook-entry")),
                    },
                    _ => Var::text(literal("null", budget)?),
                };
                self.output(frame, output, value)?;
            }
            Op::SetLoreActivation { index, value } => {
                let at = self.number(frame, index)?;
                let lore = lore(&mut frame.records, budget)?;
                // `char.globalLore[index][2] = effect.value`: a missing entry throws.
                let entry = number_index(at).and_then(|at| lore.as_mut_slice().get_mut(at)).ok_or_else(|| type_error("trigger-lorebook-entry"))?;
                set_entry(entry, "2", copy_value(value, budget)?, budget)?;
                self.store_lore(frame)?;
            }
            Op::LoreIndexOf { name, output } => {
                let name = self.src(frame, name)?;
                let index = match find_lore(lore(&mut frame.records, budget)?.as_slice(), &name.value, budget)? {
                    Some(at) => count_text(at, budget)?,
                    None => literal("-1", budget)?,
                };
                self.output_text(frame, output, index)?;
            }
            Op::AllLore { output } => {
                let mut contents = Vec::new();
                for entry in lore(&mut frame.records, budget)?.as_slice() {
                    if let Some(content) = member(entry, "content", budget)? { contents.push(copy_value(content, budget)?); }
                }
                let json = stringify(&array(contents, budget)?, budget)?;
                self.output_text(frame, output, json)?;
            }
            Op::LoreByName { name, output } => {
                let name = self.src(frame, name)?;
                let mut comments = Vec::new();
                for (at, entry) in lore(&mut frame.records, budget)?.as_slice().iter().enumerate() {
                    if let Some(comment) = member(entry, "comment", budget)? { comments.push((at, copy_value(comment, budget)?)); }
                }
                // `testEach(name, 'i', comments)` compiles `new RegExp(name, 'i')` only for a batch with comments, and
                // tests each comment's string.
                let mut found = Vec::new();
                if !comments.is_empty() {
                    let source = match name.value {
                        Value::Undefined => literal("", budget)?,
                        value => string_of(Var { value, id: 0 }, budget)?,
                    };
                    let pattern = self.pattern(&source, &literal("i", budget)?)?;
                    for (at, comment) in comments {
                        let input = string_of(Var { value: comment, id: 0 }, budget)?;
                        match pattern.exec(&input, 0, budget) {
                            // A comment whose test ran out of time in an earlier run, and only that one, has no match.
                            Err(StageError::Limit(name)) if name == "regex-left-out" => {}
                            // A stopped test keeps the earlier results and leaves out the rest.
                            Err(error) if stopped_search(&error) => break,
                            matched => if matched?.is_some() { found.push(Value::Number(at as f64)); },
                        }
                    }
                }
                let json = stringify(&array(found, budget)?, budget)?;
                self.output_text(frame, output, json)?;
            }
            Op::LoreByIndex { index, output } => {
                let at = self.number(frame, index)?;
                let lore = lore(&mut frame.records, budget)?;
                // An entry within the length whose `content` is not `undefined` gives that content as it is.
                let content = match number_index(at).and_then(|at| lore.as_slice().get(at)) {
                    Some(entry) => member(entry, "content", budget)?.map(|content| copy_value(content, budget)).transpose()?,
                    None => None,
                };
                let value = match content { Some(content) => self.vars.fresh(content), None => Var::text(literal("null", budget)?) };
                self.output(frame, output, value)?;
            }
            Op::CreateLore { name, key, content, order } => {
                let name = self.src(frame, name)?;
                let key = self.src(frame, key)?;
                let content = self.src(frame, content)?;
                let order = self.number(frame, order)?;
                let lore = lore(&mut frame.records, budget)?;
                let mut entry = Value::Object(OwnedVec::new(budget)?);
                let fields = [("key", key.value), ("comment", name.value), ("content", content.value), ("mode", Value::Text(literal("normal", budget)?)),
                    ("insertorder", Value::Number(if order.is_nan() { 100.0 } else { order })), ("alwaysActive", Value::Bool(false)),
                    ("secondkey", Value::Text(literal("", budget)?)), ("selective", Value::Bool(false))];
                for (field, value) in fields { entry.define(literal(field, budget)?, value, budget)?; }
                lore.push(entry)?;
                self.store_lore(frame)?;
            }
            Op::ModifyLoreAt { index, name, key, content, order } => {
                let at = self.number(frame, index)?;
                let lore = lore(&mut frame.records, budget)?;
                // A missing or falsy entry ends the effect without a write.
                let Some(at) = number_index(at).filter(|&at| lore.as_slice().get(at).is_some_and(Value::truthy)) else { return Ok(()) };
                let mut changed = false;
                let result = self.modify_lore_at(frame, at, [name, key, content, order], &mut changed);
                // The stored character holds the array a write of this invocation stored, which the fields set before
                // the throw changed in place.
                if result.is_err() && changed && self.stored.lore_owner == Some(frame.records.id) { self.store_lore(frame)?; }
                result?;
                self.store_lore(frame)?;
            }
            Op::DeleteLoreAt { index } => {
                let at = self.number(frame, index)?;
                let lore = lore(&mut frame.records, budget)?;
                let Some(at) = number_index(at).filter(|&at| lore.as_slice().get(at).is_some_and(Value::truthy)) else { return Ok(()) };
                let mut values = into_elements(std::mem::replace(&mut frame.records.lore, Value::Undefined));
                values.remove(at);
                frame.records.lore = array(values, budget)?;
                self.store_lore(frame)?;
            }
            Op::SetLoreAlwaysActive { index, value } => {
                let at = self.number(frame, index)?;
                let lore = lore(&mut frame.records, budget)?;
                let Some(entry) = number_index(at).and_then(|at| lore.as_mut_slice().get_mut(at)).filter(|entry| entry.truthy()) else { return Ok(()) };
                set_entry(entry, "alwaysActive", copy_value(value, budget)?, budget)?;
                self.store_lore(frame)?;
            }
            Op::GetDesc { output } => {
                let desc = self.vars.fresh(copy_value(&frame.records.desc, budget)?);
                self.output(frame, output, desc)?;
            }
            Op::SetDesc { value } => {
                let value = self.src(frame, value)?.value;
                let written = copy_value(&value, budget)?;
                self.store_desc(frame, written, Effect::CharacterValue { field: literal("desc", budget)?, value })?;
            }
            Op::GetPersona { output } => {
                // `(db.personaPrompt ?? '') || (db.personas[db.selectedPersona]?.personaPrompt ?? '')`.
                let saved = self.stored.selected.as_ref().filter(|prompt| !matches!(prompt, Value::Null | Value::Undefined));
                let prompt = match (&self.stored.persona, saved) {
                    (current, _) if current.truthy() => copy_value(current, budget)?,
                    (_, Some(saved)) => copy_value(saved, budget)?,
                    _ => Value::Text(literal("", budget)?),
                };
                let prompt = self.vars.fresh(prompt);
                self.output(frame, output, prompt)?;
            }
            Op::SetPersona { value } => {
                let value = self.src(frame, value)?.value;
                // TS writes only when the selected persona exists.
                let Some(selected) = self.stored.selected.as_mut() else { return Ok(()) };
                *selected = copy_value(&value, budget)?;
                self.stored.persona = copy_value(&value, budget)?;
                let effect = Effect::PersonaPrompt { value };
                self.sync()?;
                // `{{persona}}` reads the persona the conversation binds, else the root's prompt.
                if !self.stored.bound_elsewhere { self.processor.apply(&effect, budget)?; }
                self.effects.writes.push(effect);
            }
            Op::GetGlobalNote { output } => {
                let note = match &frame.records.note {
                    Value::Null | Value::Undefined => Var::text(literal("", budget)?),
                    note => {
                        let note = copy_value(note, budget)?;
                        self.vars.fresh(note)
                    }
                };
                self.output(frame, output, note)?;
            }
            Op::SetGlobalNote { value } => {
                let value = self.src(frame, value)?.value;
                frame.records.note = copy_value(&value, budget)?;
                self.emit(Effect::CharacterValue { field: literal("replaceGlobalNote", budget)?, value })?;
            }
            _ => return Err(invalid("trigger-record")),
        }
        Ok(())
    }

    /// The fields `v2ModifyLorebookByIndex` sets in turn on the entry at `at`, each `{{slot}}` of the new value replaced by
    /// the entry's current field (`|| ''`, and `insertorder || 100`); an insert order that is not a number leaves it.
    /// `changed` is set once a field is set.
    fn modify_lore_at(&mut self, frame: &mut Frame, at: usize, sources: [&Src; 4], changed: &mut bool) -> Result<(), StageError> {
        let budget = self.budget;
        for (field, source) in ["comment", "key", "content", "insertorder"].into_iter().zip(sources) {
            let value = self.src(frame, source)?;
            let value = receiver(value)?;
            let lore = lore(&mut frame.records, budget)?;
            let entry = lore.as_mut_slice().get_mut(at).ok_or_else(|| invalid("trigger-lorebook-entry"))?;
            let key: Vec<u16> = field.encode_utf16().collect();
            let current = match property(entry, &key, budget)? {
                Property::Value(value) if value.truthy() => Some(copy_value(value, budget)?),
                _ => None,
            };
            let order = field == "insertorder";
            let current = match current {
                Some(current) => string_of(Var { value: current, id: 0 }, budget)?,
                None => literal(if order { "100" } else { "" }, budget)?,
            };
            let replaced = slot(&value, &current, budget)?;
            let replaced = if order {
                let number = to_number(&replaced, budget)?;
                if number.is_nan() { continue; }
                Value::Number(number)
            } else {
                Value::Text(replaced)
            };
            set_entry(entry, field, replaced, budget)?;
            *changed = true;
        }
        Ok(())
    }

    /// `risuChatParser(text, { chara: char })` against the trigger variables, or in a display run the conversation's.
    fn parse(&mut self, frame: &mut Frame, input: &Text) -> Result<Text, StageError> {
        let output = if self.vars.is_display() {
            self.parse_conversation(input)?
        } else {
            let mut scope = Scope { vars: &mut self.vars, frame, effects: &mut *self.effects };
            self.processor.process_scoped(input, &TextContext::default(),
                TextScope { variables: &mut scope, trigger_id: self.current_id.as_ref() }, self.budget)?
        };
        self.sync()?;
        Ok(output)
    }

    fn parse_conversation(&mut self, input: &Text) -> Result<Text, StageError> {
        let mut scope = ConversationScope { vars: &self.vars };
        self.processor.process_scoped(input, &TextContext::default(),
            TextScope { variables: &mut scope, trigger_id: self.current_id.as_ref() }, self.budget)
    }

    /// `processMultiCommand` parses arguments after substituting the previous result. The selected chat
    /// already includes this run's writes, and a command never reads or assigns the trigger's locals.
    fn commands(&mut self, run: &mut Pipeline) -> Result<(), StageError> {
        let budget = self.budget;
        while let Some(cmd) = run.commands.get(run.next) {
            run.next += 1;
            budget.work(1)?;
            let arg = self.parse_conversation(&cmd.argument(&run.pipe, budget)?)?;
            let key = cmd.key.as_ref().map(|key| self.parse_conversation(key)).transpose()?;
            let labels = cmd.labels.as_ref().map(|labels| self.parse_conversation(labels)).transpose()?;
            let kind = cmd.kind;
            let (waiting, call) = match kind {
                CommandKind::Notice => (Waiting::Page, PageCall::Normal(Value::Text(arg))),
                CommandKind::Speak => (Waiting::Page, PageCall::Speak(arg)),
                CommandKind::Input => (Waiting::Pipe, PageCall::Input { message: Value::Text(arg), default: None }),
                CommandKind::Buttons => match labels.map(|labels| parse(&labels, budget)).transpose()?.flatten() {
                    Some(labels @ Value::Array(_)) => (Waiting::Pipe, PageCall::Select { options: into_elements(labels), display: Value::Undefined }),
                    _ => continue,
                },
                CommandKind::Pass => { run.pipe = arg; continue }
                CommandKind::Len => {
                    if let Some(Value::Array(values)) = parse(&arg, budget)? { run.pipe = count_text(values.as_slice().len(), budget)?; }
                    continue;
                }
                CommandKind::GetVar | CommandKind::SetVar | CommandKind::AddVar => {
                    let key = match key { Some(key) => key, None => literal("undefined", budget)? };
                    let name = units(&key);
                    if kind == CommandKind::GetVar {
                        run.pipe = match self.vars.command_value(&name, budget)? {
                            Value::Undefined | Value::Null => literal("null", budget)?,
                            value => value.to_text(budget)?,
                        };
                        continue;
                    }
                    let value = if kind == CommandKind::AddVar {
                        let current = number_of(self.vars.command_value(&name, budget)?, budget)?;
                        let amount = to_number(&arg, budget)?;
                        number_to_text(current + amount, budget)?
                    } else { arg };
                    write_chat_var(&mut self.vars, self.effects, &key, &name, Var::text(value), budget)?;
                    self.sync()?;
                    run.pipe = literal("", budget)?;
                    continue;
                }
                CommandKind::Unknown => return Ok(()),
                // `/trigger` returns nothing, which the next command reads as the text `undefined`.
                CommandKind::Trigger => {
                    let target = if arg.len_units() == 0 { Selector::Mode("manual") } else { Selector::Name(arg) };
                    if self.program.triggers.iter().any(|trigger| trigger.selected(&target) && trigger.body.is_none()) { return Err(invalid("trigger-command-call")); }
                    run.pipe = literal("undefined", budget)?;
                    self.called = Some(Called::Command(target));
                    return Ok(());
                }
                CommandKind::MultiSend if sends_apart(self.mode) => {
                    self.sends.push(arg);
                    run.pipe = literal("", budget)?;
                    continue;
                }
                _ => {
                    self.edit_by_command(kind, arg)?;
                    if kind == CommandKind::MultiSend { run.pipe = literal("", budget)?; }
                    continue;
                }
            };
            self.waiting = Some((waiting, HostRequest::Page(call)));
            return Ok(());
        }
        Ok(())
    }

    /// The commands that edit the conversation (`src/ts/conversationMutations.ts`). The effects after one read what it
    /// left, where TS edits the stored conversation beside the copy the trigger reads.
    fn edit_by_command(&mut self, kind: CommandKind, arg: Text) -> Result<(), StageError> {
        let budget = self.budget;
        match kind {
            CommandKind::Send => self.append(MessageRole::User, arg),
            CommandKind::SendAs => self.append(MessageRole::Char, arg),
            // The generation this trigger belongs to holds the reservation, so the messages are added and none is sent.
            CommandKind::MultiSend => {
                let mut texts = split(&units(&arg), &units(&literal("|||", budget)?), budget)?;
                let clear = texts.first().map(|text| text.trim(budget)).transpose()?.is_some_and(|text| equals(&text, "clear"));
                if clear { texts.remove(0); }
                for text in texts {
                    if clear { self.edit_message(MessageEdit::Cut { start: 0.0, end: Some(0.0) })?; }
                    self.append(MessageRole::User, text)?;
                }
                Ok(())
            }
            CommandKind::Comment => {
                let Some(row) = self.chat.messages.last() else { return Err(type_error("trigger-command-comment")) };
                let mut comment = literal("<Comment>\n", budget)?;
                comment.append(&arg)?;
                comment.append(&literal("\n</Comment>", budget)?)?;
                let data = add(row.data.copy(budget)?, Var::text(comment), budget)?.value;
                self.edit_message(MessageEdit::SetData { index: (self.chat.total() - 1) as f64, data })
            }
            CommandKind::Cut => {
                let argument = units(&arg);
                match script::cut(&argument, budget)? {
                    Cut::Slice { start, end } => self.edit_message(MessageEdit::Cut { start, end: Some(end) }),
                    Cut::One(index) => {
                        let at = relative(index, self.chat.total()) as f64;
                        self.edit_message(MessageEdit::Cut { start: at, end: Some(at + 1.0) })
                    }
                    Cut::WithoutId => {
                        while let Some(at) = self.chat.messages.iter().position(|row| row.id.as_ref().is_some_and(|id| units(id) == argument)) {
                            budget.work(1)?;
                            self.edit_message(MessageEdit::Remove { index: (self.chat.history_start + at) as f64 })?;
                        }
                        Ok(())
                    }
                }
            }
            CommandKind::Keep => {
                let size = script::parse_int(&units(&arg));
                if size.is_nan() { return Ok(()); }
                self.edit_message(MessageEdit::Cut { start: self.chat.total() as f64 - size, end: None })
            }
            _ => Err(invalid("trigger-command")),
        }
    }

    fn append(&mut self, role: MessageRole, data: Text) -> Result<(), StageError> {
        let chat_id = self.ids.next_id(self.budget)?;
        self.edit_message(MessageEdit::Append { role, data: Value::Text(data), chat_id })
    }

    fn edit_message(&mut self, edit: MessageEdit) -> Result<(), StageError> {
        edit_chat(&mut self.chat, &mut self.vars, &edit, self.budget)?;
        self.emit(Effect::Message(edit))
    }

    fn get_var(&mut self, frame: &mut Frame, key: &Text) -> Result<Var, StageError> { read_var(&self.vars, frame, key, self.budget) }

    fn set_var(&mut self, frame: &mut Frame, key: &Text, value: Var) -> Result<(), StageError> {
        write_var(&mut self.vars, frame, self.effects, key, value, self.budget)?;
        self.sync()
    }

    fn set_text(&mut self, frame: &mut Frame, key: &Text, value: Text) -> Result<(), StageError> { self.set_var(frame, key, Var::text(value)) }

    /// Stores what the host answered for the effect the run waited on.
    fn answer(&mut self, frame: &mut Frame, waiting: Waiting, answer: Answer) -> Result<(), StageError> {
        match (waiting, answer) {
            (Waiting::Count(key), Answer::Count(count)) => self.set_text(frame, &key, count_text(count as usize, self.budget)?),
            (Waiting::Llm { output, legacy: false }, Answer::Llm(reply)) => {
                let value = llm_text(reply, self.budget)?;
                let key = self.parse(frame, &output)?;
                self.set_text(frame, &key, value)
            }
            (Waiting::Llm { output, legacy: true }, Answer::Llm(reply)) => {
                let value = legacy_llm_text(reply, self.budget)?;
                self.set_text(frame, &output, value)
            }
            (Waiting::Similarity { output, legacy }, Answer::Similarity(found)) => self.store_similar(frame, &output, legacy, found),
            (Waiting::Lua, Answer::Lua(reply)) => self.lua_reply(frame, reply),
            (Waiting::Page | Waiting::Loop, Answer::Page(HostReply::Value(_))) => Ok(()),
            (Waiting::Dialog { output, parse }, Answer::Page(HostReply::Value(value))) => {
                let key = if parse { self.parse(frame, &output)? } else { output };
                let value = self.vars.fresh(value);
                self.set_var(frame, &key, value)
            }
            (Waiting::Pipe, Answer::Page(HostReply::Value(value))) => {
                if let Some(pipeline) = &mut frame.pipeline { pipeline.pipe = string_of(Var { value, id: 0 }, self.budget)?; }
                Ok(())
            }
            (Waiting::Page | Waiting::Dialog { .. } | Waiting::Pipe | Waiting::Loop, Answer::Page(reply)) => thrown(reply),
            _ => Err(invalid("trigger-waiting")),
        }
    }

    /// The `runScripted` call of the `triggerlua` effect at `index` (`src/ts/process/triggers.ts:1729-1747`): its mode
    /// is the event, or for a manual run the `manualName` (`mode === 'manual' ? arg.manualName : mode`, which
    /// `runScripted` reads as `manual` when nullish), and every manual run, a called one included, has the user-started
    /// deadline (`userStarted: mode === 'manual'`). The view lists the locals the trigger's `getVar` reads first and the
    /// effects this run still holds. The prompt owner's `take_effects` receives variable and note writes before the
    /// request goes out. The buffered output owner leaves those writes in the draft along with the message edits.
    fn lua_request(&mut self, frame: &Frame, low_level: bool, index: usize, code: &Text) -> Result<HostRequest, StageError> {
        let budget = self.budget;
        let (trigger, target) = self.site.ok_or_else(|| invalid("trigger-stack"))?;
        let (mode, entry) = match target {
            Target::Top => {
                let mode = match self.mode {
                    "start" => TriggerMode::Start,
                    "output" => TriggerMode::Output,
                    "input" => TriggerMode::Input,
                    "manual" => TriggerMode::Manual,
                    _ => return Err(invalid("trigger-mode")),
                };
                let entry = match (mode, self.manual_name) {
                    (TriggerMode::Manual, Some(name)) => name.copy(budget)?,
                    _ => literal(self.mode, budget)?,
                };
                (mode, entry)
            }
            Target::Call { trigger, effect } => {
                let op = self.program.triggers.get(trigger).and_then(|trigger| trigger.body.as_ref())
                    .and_then(|body| body.effects.get(effect)).map(|effect| &effect.op);
                let Some(Op::RunTrigger { entry, .. }) = op else { return Err(invalid("trigger-admission")) };
                (TriggerMode::Manual, entry.copy(budget)?)
            }
            Target::Command(at) => match self.stored.named.get(at) {
                Some(Selector::Name(name)) => (TriggerMode::Manual, name.copy(budget)?),
                _ => (TriggerMode::Manual, literal("manual", budget)?),
            },
        };
        let deadline = if mode == TriggerMode::Manual { LuaDeadline::UserStarted } else { LuaDeadline::Listener };
        let mut effects = Vec::new();
        for effect in self.stored.published.iter().chain(self.effects.writes.iter()) {
            if self.buffered_output || matches!(effect, Effect::Message(_)) { effects.push(effect.copy(budget)?); }
        }
        let mut locals = Vec::new();
        for (key, value) in frame.locals.visible(frame.indent, budget)? {
            locals.push((text(key, budget)?, copy_value(&value.value, budget)?));
        }
        let call = LuaCall { code: code.copy(budget)?, entry, low_level, deadline };
        Ok(HostRequest::Lua { trigger: LuaTrigger::Effect { trigger, effect: index, call }, mode: LuaMode::Trigger(mode),
            payload: Value::Undefined, view: LuaView { effects, locals } })
    }

    /// What the `triggerlua` call did, as the trigger takes `runScripted`'s result: each `setChatVar` through the
    /// trigger's `setVar` (a local of the current indent first, `:1361-1390`), each chat edit on the chat the run reads
    /// (`adoptChat(result.chat)`), and `stopSending` onto the invocation's. A Lua error inside the handler is caught by
    /// `runScripted` (`src/ts/process/scriptings.ts:1538-1551`), so the host answers it as a reply with the writes made
    /// before it. A failure is the error `runScripted` throws when the code's top level fails (`:1447-1452`), which ends
    /// the run as a thrown trigger.
    fn lua_reply(&mut self, frame: &mut Frame, reply: HostReply) -> Result<(), StageError> {
        let LuaReply { effects, stop_sending, .. } = match reply {
            HostReply::Lua(reply) => reply,
            // A value without effects or a stop.
            HostReply::Value(_) => return Ok(()),
            HostReply::Failed { message } => return Err(StageError::Host(message.units().collect())),
            HostReply::Cancelled => return Err(StageError::Cancelled),
            HostReply::Unsupported(name) => return Err(StageError::Unsupported(name)),
            _ => return Err(invalid("trigger-lua-reply")),
        };
        // A script writes a field only until another writer changes it, so the other one's value is the later.
        let taken = std::mem::take(&mut self.stored.taken);
        for effect in effects {
            self.budget.work(1)?;
            match effect {
                Effect::CharacterField { field, value } if taken.contains(&field) => {
                    if field.equals_ascii(b"desc") {
                        frame.records.desc = Value::Text(value.copy(self.budget)?);
                        frame.records.wrote_desc = true;
                        self.sync()?;
                        self.processor.apply(&Effect::CharacterField { field, value }, self.budget)?;
                    }
                }
                Effect::ChatVariable { name, value } => {
                    let value = self.vars.fresh(value);
                    self.set_var(frame, &name, value)?;
                }
                Effect::Message(mut edit) => {
                    if let (true, MessageEdit::SetData { index, .. }) = (self.buffered_output, &mut edit) {
                        // Resolve from the chat with the reply appended. The receipt edits earlier
                        // rows against the pre-append history and saves the reply's final row separately.
                        let start = self.chat.history_start;
                        let Some(local) = window_at_index(*index, start, self.chat.messages.len()) else { continue };
                        *index = (start + local) as f64;
                    }
                    edit_chat(&mut self.chat, &mut self.vars, &edit, self.budget)?;
                    self.emit(Effect::Message(edit))?;
                }
                effect @ (Effect::CharacterField { .. } | Effect::ChatField { .. }) if (!self.buffered_output || self.record_writes) && lua_record(&effect) => {
                    // CBS reads the selected name and greeting directly. Only description reads the invocation's clone.
                    let desc = match &effect {
                        Effect::CharacterField { field, value } if field.equals_ascii(b"desc") => Some(Value::Text(value.copy(self.budget)?)),
                        _ => None,
                    };
                    match desc {
                        Some(desc) => self.store_desc(frame, desc, effect)?,
                        None => self.emit(effect)?,
                    }
                }
                _ => return Err(unsupported("trigger-lua-effect")),
            }
        }
        if stop_sending { frame.stop = true; }
        Ok(())
    }

    /// `setVar(risuChatParser(outputVar), found.join('§'))`.
    fn store_similar(&mut self, frame: &mut Frame, output: &Text, legacy: bool, found: Vec<Text>) -> Result<(), StageError> {
        let key = if legacy { output.copy(self.budget)? } else { self.parse(frame, output)? };
        let mut joined = literal("", self.budget)?;
        for (index, document) in found.iter().enumerate() {
            self.budget.work(1)?;
            if index != 0 { joined.append(&text(&[0xA7], self.budget)?)?; }
            joined.append(document)?;
        }
        self.set_text(frame, &key, joined)
    }

    /// `parseChatML(value)`, with its `risuChatParser` pass over each content in order, else
    /// `[{ role: 'user', content: value }]`.
    fn chat_ml(&mut self, frame: &mut Frame, value: &Text) -> Result<Vec<PromptMessage>, StageError> {
        let units: Vec<u16> = value.units().collect();
        let Some(parts) = parse_chat_ml(&units, self.budget)? else {
            return Ok(vec![PromptMessage::new(Role::User, value.copy(self.budget)?)]);
        };
        let mut messages = Vec::new();
        for part in parts {
            let content = self.parse(frame, &text(&part.content, self.budget)?)?;
            let mut thoughts = Vec::new();
            for thought in &part.thoughts { thoughts.push(text(thought, self.budget)?); }
            let mut message = PromptMessage::new(part.role, content);
            message.thoughts = Some(thoughts);
            messages.push(message);
        }
        Ok(messages)
    }

    fn set_literal(&mut self, frame: &mut Frame, key: &Text, value: &str) -> Result<(), StageError> {
        let value = literal(value, self.budget)?;
        self.set_text(frame, key, value)
    }

    /// `setVar(risuChatParser(outputVar), value)`.
    fn output(&mut self, frame: &mut Frame, var: &Text, value: Var) -> Result<(), StageError> {
        let key = self.parse(frame, var)?;
        self.set_var(frame, &key, value)
    }

    fn output_text(&mut self, frame: &mut Frame, var: &Text, value: Text) -> Result<(), StageError> { self.output(frame, var, Var::text(value)) }

    fn output_literal(&mut self, frame: &mut Frame, var: &Text, value: &str) -> Result<(), StageError> {
        let value = literal(value, self.budget)?;
        self.output_text(frame, var, value)
    }

    fn store(&mut self, frame: &mut Frame, output: &Text, tried: Tried<Var>, fallback: &str) -> Result<(), StageError> {
        match tried {
            Tried::Value(value) => self.output(frame, output, value),
            Tried::Before => self.output_literal(frame, output, fallback),
            Tried::After => {
                self.parse(frame, output)?;
                self.output_literal(frame, output, fallback)
            }
        }
    }

    /// `value ?? 'null'` for a property a `setVar` stores. A function read through a prototype is no value.
    fn property_value(&mut self, property: Property<'_>) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        Ok(Tried::Value(match property {
            Property::Throws => return Ok(Tried::After),
            Property::Missing | Property::Other | Property::Value(Value::Null | Value::Undefined) => Var::text(literal("null", budget)?),
            Property::Value(value) => self.vars.fresh(copy_value(value, budget)?),
            Property::Unit(unit) => Var::text(text(&[unit], budget)?),
            Property::Length(length) => Var { value: Value::Number(length as f64), id: 0 },
        }))
    }

    /// The value of `xType === 'value' ? parse(x) : getVar(parse(x))`.
    fn src(&mut self, frame: &mut Frame, src: &Src) -> Result<Var, StageError> {
        match src {
            Src::Value(text) => Ok(Var::text(self.parse(frame, text)?)),
            Src::Var(text) => {
                let key = self.parse(frame, text)?;
                self.get_var(frame, &key)
            }
        }
    }

    /// `String(src)`.
    fn src_string(&mut self, frame: &mut Frame, src: &Src) -> Result<Text, StageError> {
        let value = self.src(frame, src)?;
        string_of(value, self.budget)
    }

    /// `Number(src)`.
    fn number(&mut self, frame: &mut Frame, src: &Src) -> Result<f64, StageError> {
        let value = self.src(frame, src)?;
        Ok(number_of(&value.value, self.budget)?)
    }

    /// `JSON.parse(getVar(name))` in a `try`.
    fn parsed_var(&mut self, frame: &mut Frame, name: &Text) -> Caught<Value> {
        let value = self.get_var(frame, name)?;
        parse_value(value, self.budget)
    }

    fn src_json(&mut self, frame: &mut Frame, src: &Src) -> Caught<Value> {
        let value = self.src(frame, src)?;
        parse_value(value, self.budget)
    }

    /// A property key from `ToPropertyKey`, in a `try`: `None` where it throws.
    fn key(&mut self, frame: &mut Frame, src: &Src) -> Caught<Vec<u16>> {
        let value = self.src(frame, src)?;
        Ok(caught_string(value, self.budget)?.map(|key| units(&key)))
    }

    fn pattern(&mut self, source: &Text, flags: &Text) -> Result<Box<dyn Pattern + Send>, StageError> {
        let compiled = self.patterns.compile(source, flags, self.budget);
        if matches!(&compiled, Err(StageError::Invalid(_))) { *self.rejected = Some((source.copy(self.budget)?, flags.copy(self.budget)?)); }
        compiled
    }

    /// [`Self::search_with`], where a search that a limit stopped has no match, as `unmatchedRegexOperation` gives none.
    fn exec(&mut self, source: Var, flags: Var, input: Var) -> Result<Option<Vec<Option<Vec<u16>>>>, StageError> {
        match self.search_with(source, flags, input) {
            Err(error) if stopped_search(&error) => Ok(None),
            found => found,
        }
    }

    /// `regexOperation('exec', source, flags, input)`, which converts each argument to a string; `None` for no match.
    /// A pattern JS rejects is `Invalid`.
    fn search_with(&mut self, source: Var, flags: Var, input: Var) -> Result<Option<Vec<Option<Vec<u16>>>>, StageError> {
        let source = string_of(source, self.budget)?;
        let flags = string_of(flags, self.budget)?;
        let pattern = self.pattern(&source, &flags)?;
        let input = string_of(input, self.budget)?;
        let Some(found) = pattern.exec(&input, 0, self.budget)? else { return Ok(None) };
        let input = units(&input);
        Ok(Some(found.groups.into_iter().map(|range| range.map(|range| input[range].to_vec())).collect()))
    }

    /// `replaceRegexMatches(source, matches, callback)` over the matches `input.replace(regex, ...)` visits. A search that
    /// a limit stopped leaves the source as it is.
    fn replace(&mut self, source: Var, regex: Var, flags: Var, format: &Var, replacement: &Var) -> Result<Text, StageError> {
        let budget = self.budget;
        let regex = string_of(regex, budget)?;
        let flags = string_of(flags, budget)?;
        let pattern = self.pattern(&regex, &flags)?;
        // `input.replace`: any other value has no such method.
        let input = receiver(source)?;
        let flags = units(&flags);
        let global = flags.contains(&u16::from(b'g'));
        let unicode = flags.contains(&u16::from(b'u')) || flags.contains(&u16::from(b'v'));
        let named = !pattern.group_names().is_empty();
        let source = units(&input);
        let mut parts = Vec::new();
        let (mut end, mut last) = (0, 0);
        loop {
            let found = match pattern.exec_units(&source, last, budget) {
                Err(error) if stopped_search(&error) => return Ok(input),
                found => found?,
            };
            let Some(found) = found else { break };
            budget.work(1)?;
            let range = found.groups.first().cloned().flatten().ok_or(Error::Invariant("pattern-match"))?;
            // `lastIndex` steps past an empty match.
            last = if range.is_empty() { advance(&source, range.end, unicode) } else { range.end };
            parts.push(Value::Text(text(&source[end.min(range.start)..range.start], budget)?));
            let mut groups = Vec::with_capacity(found.groups.len() + 1);
            groups.push(Some(source[range.clone()].to_vec()));
            for group in &found.groups[1..] { groups.push(group.clone().map(|group| source[group].to_vec())); }
            if named { groups.push(if range.start == 0 { None } else { Some(units(&count_text(range.start, budget)?)) }); }
            parts.push(piece(&groups, format, replacement, budget)?);
            end = range.end;
            if !global || last > source.len() { break; }
        }
        parts.push(Value::Text(text(&source[end.min(source.len())..], budget)?));
        // `parts.join('')`.
        let empty = literal("", budget)?;
        join(&parts, &empty, budget)?.ok_or_else(|| type_error("trigger-join"))
    }

    /// `regexOperation('split', pattern, flags, source)`, where a group that took no part is `undefined`. A search that a
    /// limit stopped gives the source alone.
    fn split_regex(&mut self, source: &Var, delimiter: &Text) -> Result<Vec<Value>, StageError> {
        match self.split_with(source, delimiter) {
            Err(error) if stopped_search(&error) => Ok(vec![copy_value(&source.value, self.budget)?]),
            parts => parts,
        }
    }

    fn split_with(&mut self, source: &Var, delimiter: &Text) -> Result<Vec<Value>, StageError> {
        let budget = self.budget;
        let (regex, mut flags) = split_pattern(delimiter, budget)?;
        // `exec` starts at an index only for a global pattern.
        if !units(&flags).contains(&u16::from(b'g')) { flags.append(&literal("g", budget)?)?; }
        let pattern = self.patterns.compile(&regex, &flags, budget)?;
        let Value::Text(input) = &source.value else { return Err(type_error("trigger-string-method")) };
        let source = units(input);
        let unicode = units(&flags).contains(&u16::from(b'u'));
        let mut parts = Vec::new();
        if source.is_empty() {
            if pattern.exec(input, 0, budget)?.is_none() { parts.push(Value::Text(input.copy(budget)?)); }
            return Ok(parts);
        }
        let (mut end, mut from) = (0, 0);
        while from < source.len() {
            budget.work(1)?;
            let Some(found) = pattern.exec_units(&source, from, budget)? else { break };
            let range = found.groups.first().cloned().flatten().ok_or(Error::Invariant("pattern-match"))?;
            if range.start >= source.len() { break; }
            if range.end == end {
                from = advance(&source, range.start, unicode);
                continue;
            }
            parts.push(Value::Text(text(&source[end..range.start], budget)?));
            for group in &found.groups[1..] {
                parts.push(match group { Some(group) => Value::Text(text(&source[group.clone()], budget)?), None => Value::Null });
            }
            end = range.end;
            from = end;
        }
        parts.push(Value::Text(text(&source[end..], budget)?));
        Ok(parts)
    }

    /// `chat.message.slice(start).map(v => v.data).join(' ')`, each `data` read as text: an array or object is empty.
    fn joined(&self, start: f64) -> Result<Text, StageError> {
        let start = relative(start, self.chat.messages.len());
        let mut output = literal("", self.budget)?;
        for (index, message) in self.chat.messages[start..].iter().enumerate() {
            self.budget.work(1)?;
            if index != 0 { output.append(&literal(" ", self.budget)?)?; }
            if let Some(data) = message.data.value.stored_text(self.budget)? { output.append(&data)?; }
        }
        Ok(output)
    }

    /// The `strict`, `loose` and `regex` searches of `exists` and `v2QuickSearchChat`; `None` for any other kind.
    fn search(&mut self, kind: Option<&Text>, haystack: &Text, needle: Var) -> Result<Option<bool>, StageError> {
        let Some(kind) = kind else { return Ok(None) };
        if equals(kind, "strict") {
            // `includes` finds only a string among the words.
            let words = split(&units(haystack), &[u16::from(b' ')], self.budget)?;
            Ok(Some(words.into_iter().any(|word| strict(&Value::Text(word), &needle.value))))
        } else if equals(kind, "loose") {
            let haystack = units(&case(&units(haystack), false, self.budget)?);
            let needle = units(&case(&units(&receiver(needle)?), false, self.budget)?);
            Ok(Some(index_of(&haystack, &needle).is_some()))
        } else if equals(kind, "regex") {
            let flags = Var::text(literal("", self.budget)?);
            let haystack = Var::text(haystack.copy(self.budget)?);
            Ok(Some(self.exec(needle, flags, haystack)?.is_some()))
        } else {
            Ok(None)
        }
    }

    /// Runs the invocations on `stack`, the run's own at the bottom and each nested `v2RunTrigger` invocation above
    /// it, bounded by `Limits::max_depth`, until they end or an effect waits for the host.
    fn invoke(&mut self, stack: &mut Vec<Invocation>) -> Result<Flow, StageError> {
        let program = self.program;
        loop {
            self.budget.check()?;
            let current = stack.last_mut().ok_or_else(|| invalid("trigger-stack"))?;
            if self.stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                current.active = None;
                current.trigger = program.triggers.len();
            }
            if let Some(active) = current.active.as_mut() {
                let body = program.triggers.get(current.trigger).and_then(|trigger| trigger.body.as_ref())
                    .ok_or_else(|| invalid("trigger-admission"))?;
                if (active.index as usize) < body.effects.len() {
                    self.budget.work(1)?;
                    let at = active.index as usize;
                    // Display and request skip disallowed effects before `currentIndent` changes (`:1541-1546`).
                    // The indent and the local scopes carry into the next trigger's conditions.
                    if body.effects[at].skip {
                        active.index += 1;
                        continue;
                    }
                    current.frame.indent = body.effects[at].indent;
                    self.site = Some((current.trigger, current.target));
                    active.index = self.effect(&mut current.frame, active.low_level, body, at, &mut active.counts)? + 1;
                    if self.loop_pauses && matches!(body.effects[at].op, Op::EndIndent { end_of_loop: true, .. }) {
                        active.rounds += 1;
                        if active.rounds > 100 {
                            active.rounds = 0;
                            self.waiting = Some((Waiting::Loop, HostRequest::Wait { milliseconds: 1 }));
                        }
                    }
                    if std::mem::take(&mut self.returned) {
                        let done = stack.pop().ok_or_else(|| invalid("trigger-stack"))?;
                        let Some(parent) = stack.last_mut() else {
                            self.returned = true;
                            return Ok(Flow::Done(Invoked { stop: false, send_ai: false }));
                        };
                        // A called run without a result leaves its caller's `stopSending` alone.
                        if done.frame.records.wrote_desc || done.frame.records.wrote_lore { self.read_records(&parent.frame.records, &done.frame.records)?; }
                        if let Some(system) = done.caller_system { self.system = system; }
                        continue;
                    }
                    if let Some((waiting, request)) = self.waiting.take() { return Ok(Flow::Waiting { waiting, request }); }
                    if let Some(called) = self.called.take() {
                        let (target, recursive, stop, caller_system) = match called {
                            Called::Effect => (Target::Call { trigger: current.trigger, effect: at }, current.frame.recursive, current.frame.stop, None),
                            Called::Command(selector) => {
                                self.stored.named.push(selector);
                                let empty = || literal("", self.budget);
                                let system = std::mem::replace(&mut self.system, [empty()?, empty()?, empty()?]);
                                (Target::Command(self.stored.named.len() - 1), 0, false, Some(system))
                            }
                        };
                        if stack.len() > self.budget.limits().max_depth { return Err(StageError::Limit(Cow::Borrowed("depth"))); }
                        // A nested run sets `CurrentTriggerIdStore` to null and, being manual, leaves it there
                        // (`:1216-1220`, `:3062`).
                        self.current_id = None;
                        self.stored.invocations += 1;
                        let caller = stack.last().ok_or_else(|| invalid("trigger-stack"))?;
                        let records = caller.frame.records.called(self.stored.invocations, self.budget)?;
                        stack.push(Invocation { caller_system, ..Invocation::new(target, recursive, stop, records) });
                    }
                    continue;
                }
                current.active = None;
                current.trigger += 1;
                continue;
            }
            if let Some(trigger) = program.triggers.get(current.trigger) {
                if !trigger.selected(selector(program, self.top, &self.stored.named, current.target)?) {
                    current.trigger += 1;
                    continue;
                }
                let body = trigger.body.as_ref().ok_or_else(|| invalid("trigger-admission"))?;
                let mut passes = true;
                for condition in &body.conditions {
                    if !self.condition(&mut current.frame, condition)? { passes = false; break; }
                }
                if passes {
                    current.active = Some(Active { low_level: trigger.low_level, index: 0, counts: HashMap::new(), rounds: 0 });
                } else {
                    current.trigger += 1;
                }
                continue;
            }
            let done = stack.pop().ok_or_else(|| invalid("trigger-stack"))?;
            let Some(parent) = stack.last_mut() else {
                return Ok(Flow::Done(Invoked { stop: done.frame.stop, send_ai: done.frame.send_ai }));
            };
            // The nested run tokenizes the shared system prompts as they stand, and its caller adopts its `stopSending`.
            for text in &self.system {
                if text.len_units() != 0 { self.queue.push(text.copy(self.budget)?); }
            }
            match done.caller_system {
                Some(system) => self.system = system,
                None => parent.frame.stop = done.frame.stop,
            }
            // The caller's CBS reads its own copy again.
            if done.frame.records.wrote_desc || done.frame.records.wrote_lore { self.read_records(&parent.frame.records, &done.frame.records)?; }
        }
    }

    fn condition(&mut self, frame: &mut Frame, condition: &Condition) -> Result<bool, StageError> {
        let budget = self.budget;
        match condition {
            Condition::Pass => Ok(true),
            Condition::Compare { left, operator, value } => {
                let left = match left {
                    // `getVar(condition.var) ?? 'null'`.
                    Left::Var(key) => match self.get_var(frame, key)?.value {
                        Value::Null => Var::text(literal("null", budget)?),
                        other => Var { value: other, id: 0 },
                    },
                    Left::Literal(text) => Var::text(text.copy(budget)?),
                    Left::ChatIndex => Var::text(count_text(self.chat.total(), budget)?),
                };
                let right = self.parse(frame, value)?;
                // `risuChatParser` calls `replace` on what it is given.
                let left = receiver(left)?;
                let left = self.parse(frame, &left)?;
                let Some(operator) = operator else { return Ok(true) };
                let numbers = || -> Result<(f64, f64), StageError> { Ok((to_number(&left, budget)?, to_number(&right, budget)?)) };
                Ok(if equals(operator, "true") {
                    equals(&left, "true") || equals(&left, "1")
                } else if equals(operator, "=") {
                    left.equals(&right)
                } else if equals(operator, "!=") {
                    !left.equals(&right)
                } else if equals(operator, ">") {
                    let (left, right) = numbers()?;
                    !(left <= right)
                } else if equals(operator, "<") {
                    let (left, right) = numbers()?;
                    !(left >= right)
                } else if equals(operator, ">=") {
                    let (left, right) = numbers()?;
                    !(left < right)
                } else if equals(operator, "<=") {
                    let (left, right) = numbers()?;
                    !(left > right)
                } else if equals(operator, "null") {
                    equals(&left, "null")
                } else {
                    true
                })
            }
            Condition::Exists { value, kind, start } => {
                let value = self.parse(frame, value)?;
                let value = self.parse(frame, &value)?;
                let haystack = self.joined(*start)?;
                Ok(self.search(kind.as_ref(), &haystack, Var::text(value))?.unwrap_or(true))
            }
        }
    }

    /// The `v2If` / `v2IfAdvanced` comparison (`:1800-1888`).
    fn compare(&mut self, source: Var, target: Var, condition: Option<&Text>) -> Result<bool, StageError> {
        let budget = self.budget;
        let Some(condition) = condition else { return Ok(false) };
        let numbers = || -> Result<(f64, f64), StageError> { Ok((number_of(&source.value, budget)?, number_of(&target.value, budget)?)) };
        // `JSON.parse(list).includes(item)`; `None` where it throws.
        let includes = |list: &Var, item: &Var| -> Caught<bool> {
            let Some(parsed) = parse_value(list.copy(budget)?, budget)? else { return Ok(None) };
            Ok(match parsed {
                Value::Array(values) => Some(values.as_slice().iter().any(|value| same_value_zero(value, &item.value))),
                Value::Text(text) => match caught_string(item.copy(budget)?, budget)? {
                    Some(item) => Some(index_of(&units(&text), &units(&item)).is_some()),
                    None => None,
                },
                _ => None,
            })
        };
        let is = |value: &Var, literal: &str| matches!(&value.value, Value::Text(text) if equals(text, literal));
        Ok(if equals(condition, "=") || equals(condition, "!=") {
            let (left, right) = numbers()?;
            let same = if !left.is_nan() && !right.is_nan() { left == right } else { identical(&source, &target) };
            same == equals(condition, "=")
        } else if equals(condition, ">") {
            let (left, right) = numbers()?;
            left > right
        } else if equals(condition, "<") {
            let (left, right) = numbers()?;
            left < right
        } else if equals(condition, ">=") {
            let (left, right) = numbers()?;
            left >= right
        } else if equals(condition, "<=") {
            let (left, right) = numbers()?;
            left <= right
        } else if equals(condition, "∈") {
            includes(&target, &source)?.unwrap_or(false)
        } else if equals(condition, "∋") {
            includes(&source, &target)?.unwrap_or(false)
        } else if equals(condition, "∉") {
            includes(&target, &source)?.map_or(true, |found| !found)
        } else if equals(condition, "∌") {
            includes(&source, &target)?.map_or(true, |found| !found)
        } else if equals(condition, "≒") {
            let (left, right) = numbers()?;
            if left.is_nan() || right.is_nan() {
                let (source, target) = (receiver(source)?, receiver(target)?);
                // `toLocaleLowerCase()` with the root mapping: a tailored default locale is not reproduced.
                let squash = |text: &Text| -> Result<Vec<u16>, StageError> {
                    Ok(units(&case(&units(text), false, budget)?).into_iter().filter(|unit| *unit != u16::from(b' ')).collect())
                };
                squash(&source)? == squash(&target)?
            } else {
                (left - right).abs() < 0.0001
            }
        } else if equals(condition, "≡") {
            let truthy = is(&source, "true") || is(&source, "1");
            if is(&target, "true") { truthy } else if is(&target, "false") { !truthy } else { identical(&source, &target) }
        } else {
            false
        })
    }

    /// Runs the effect at `index` and returns the index the loop's `index++` continues from.
    fn effect(&mut self, frame: &mut Frame, low_level: bool, body: &'a Body, index: usize, counts: &mut HashMap<usize, f64>)
        -> Result<i64, StageError> {
        let budget = self.budget;
        let effects = &body.effects;
        let here = index as i64;
        match &effects[index].op {
            Op::Noop => {}
            Op::Return => self.returned = true,
            Op::Command { source, .. } => {
                let mut pipeline = match frame.pipeline.take() {
                    Some(saved) => saved,
                    None => {
                        let value = receiver(self.src(frame, source)?)?;
                        self.vars.flush_variables();
                        Pipeline { commands: script::pipeline(&value, budget)?, next: 0, pipe: literal("", budget)? }
                    }
                };
                // command.ts parses piped arguments with currentChar, even inside a cloned trigger invocation.
                if let Some(desc) = &self.stored.command_desc { self.processor.apply(desc, budget)?; }
                self.commands(&mut pipeline)?;
                let suspended = self.waiting.is_some() || self.called.is_some();
                if suspended && pipeline.next < pipeline.commands.len() { frame.pipeline = Some(pipeline); }
                if self.stored.command_desc.is_some() {
                    let restore = Effect::CharacterValue { field: literal("desc", budget)?, value: copy_value(&frame.records.desc, budget)? };
                    self.processor.apply(&restore, budget)?;
                }
                if frame.pipeline.is_some() { return Ok(here - 1); }
            }
            Op::SetVar { var, value, operator, modulo } => {
                let value = self.src(frame, value)?;
                let key = self.parse(frame, var)?;
                let current = self.get_var(frame, &key)?;
                let mut original = number_of(&current.value, budget)?;
                if original.is_nan() { original = 0.0; }
                let operand = |value: &Var| number_of(&value.value, budget);
                let result = match operator.as_ref() {
                    Some(operator) if equals(operator, "=") => value,
                    Some(operator) if equals(operator, "+=") => Var::text(number_to_text(original + operand(&value)?, budget)?),
                    Some(operator) if equals(operator, "-=") => Var::text(number_to_text(original - operand(&value)?, budget)?),
                    Some(operator) if equals(operator, "*=") => Var::text(number_to_text(original * operand(&value)?, budget)?),
                    Some(operator) if equals(operator, "/=") => Var::text(number_to_text(original / operand(&value)?, budget)?),
                    Some(operator) if *modulo && equals(operator, "%=") => Var::text(number_to_text(original % operand(&value)?, budget)?),
                    _ => Var::text(literal("", budget)?),
                };
                self.set_var(frame, &key, result)?;
            }
            Op::DeclareLocal { var, value, indent } => {
                let value = self.src(frame, value)?;
                let key = self.parse(frame, var)?;
                frame.locals.set(&units(&key), value, *indent, budget)?;
            }
            Op::If { source, target, condition, indent } => {
                let source = self.src(frame, source)?;
                let target = self.src(frame, target)?;
                if !self.compare(source, target, condition.as_ref())? {
                    let wanted = u64::from(*indent) + 1;
                    let mut at = index;
                    while at < effects.len() {
                        if matches!(effects[at].op, Op::EndIndent { .. }) && u64::from(effects[at].indent) == wanted {
                            if effects.get(at + 1).is_some_and(|next| matches!(next.op, Op::Else { .. }) && next.indent == *indent) {
                                at += 1;
                            }
                            break;
                        }
                        at += 1;
                    }
                    return Ok(at as i64);
                }
            }
            Op::Else { indent } => {
                let wanted = u64::from(*indent) + 1;
                let at = (index..effects.len())
                    .find(|at| matches!(effects[*at].op, Op::EndIndent { .. }) && u64::from(effects[*at].indent) == wanted)
                    .unwrap_or(effects.len());
                return Ok(at as i64);
            }
            Op::EndIndent { indent, end_of_loop } => {
                let mut at = here;
                if *end_of_loop {
                    let wanted = i64::from(*indent) - 1;
                    while at >= 0 {
                        let header = &effects[at as usize];
                        if matches!(header.op, Op::Loop | Op::LoopTimes { .. }) && i64::from(header.indent) == wanted {
                            if let Op::LoopTimes { value, .. } = &header.op {
                                let mut times = self.number(frame, value)?;
                                if times.is_nan() { times = 0.0; }
                                let count = counts.entry(at as usize).or_insert(0.0);
                                *count += 1.0;
                                if *count >= times { at = here; }
                            }
                            break;
                        }
                        at -= 1;
                    }
                }
                frame.locals.clear_from(*indent);
                return Ok(at);
            }
            Op::Loop | Op::LoopTimes { .. } => {}
            Op::BreakLoop => {
                let at = (index..effects.len())
                    .find(|at| matches!(effects[*at].op, Op::EndIndent { end_of_loop: true, .. }))
                    .unwrap_or(effects.len());
                return Ok(at as i64);
            }
            Op::RunTrigger { .. } => {
                if frame.recursive < 10 || low_level {
                    frame.recursive += 1;
                    self.called = Some(Called::Effect);
                }
            }
            Op::ConsoleLog { source } => {
                let source = self.src(frame, source)?;
                self.console.push(source.value);
            }
            // `setVar(risuChatParser(outputVar), (await tokenize(value)).toString())`.
            Op::Tokenize { value, output } => {
                let value = self.src(frame, value)?;
                let key = self.parse(frame, output)?;
                // A number counts as its text. Counting an array or an object throws.
                if matches!(value.value, Value::Array(_) | Value::Object(_)) { return Err(type_error("trigger-tokenize-value")); }
                let value = string_of(value, budget)?;
                match self.counter.count(TokenInput::Text(&value), budget)? {
                    Step::Done(count) => self.set_text(frame, &key, count_text(count as usize, budget)?)?,
                    Step::NeedsHost(request) => self.waiting = Some((Waiting::Count(key), request)),
                }
            }
            // `requestChatData` over `parseChatML(value)`, or the value as one user message, after the variables are
            // flushed (`:2090-2117`, and v1 `:1648-1674`).
            Op::RunLlm { value, model, streaming, output, legacy } => {
                // `parseChatML` trims the value.
                let value = receiver(self.src(frame, value)?)?;
                let messages = self.chat_ml(frame, &value)?;
                let request = SubRequest { mode: model.copy(budget)?, messages, options: llm_options(*streaming, budget)?,
                    collect_plugin_stream: !*legacy };
                self.waiting = Some((Waiting::Llm { output: output.copy(budget)?, legacy: *legacy }, HostRequest::Llm(request)));
            }
            // `addText(value.split('§'))` and `similaritySearch(source)` on a new `HypaProcesser` (`:2077-2088`); v1
            // (`:1676-1689`) parses `value` first.
            Op::CheckSimilarity { source, value, output, legacy } => {
                let (source, value) = if *legacy {
                    let value = self.src(frame, value)?;
                    (self.src(frame, source)?, value)
                } else {
                    let source = self.src(frame, source)?;
                    (source, self.src(frame, value)?)
                };
                let units: Vec<u16> = receiver(value)?.units().collect();
                let source = string_of(source, budget)?;
                let documents = split(&units, &[0xA7], budget)?;
                let declined = if *legacy { "trigger-effect-checkSimilarity" } else { "trigger-effect-v2CheckSimilarity" };
                let search = self.similarity.as_deref_mut().ok_or_else(|| unsupported(declined))?;
                match search.search(documents, source, budget)? {
                    Step::Done(found) => self.store_similar(frame, output, *legacy, found)?,
                    Step::NeedsHost(request) => self.waiting = Some((Waiting::Similarity { output: output.copy(budget)?, legacy: *legacy }, request)),
                }
            }
            Op::Lua { code } => {
                let request = self.lua_request(frame, low_level, index, code)?;
                self.stored.taken.clear();
                self.waiting = Some((Waiting::Lua, request));
            }
            Op::StopTrigger => return Ok(effects.len() as i64),
            Op::CutChat { start, end, defaults } => {
                let mut start = self.number(frame, start)?;
                let mut end = self.number(frame, end)?;
                if *defaults && start.is_nan() { start = 0.0; }
                if *defaults && end.is_nan() { end = self.chat.total() as f64; }
                self.chat.keep(window_slice(start, Some(end), self.chat.history_start, self.chat.messages.len()));
                self.emit(Effect::Message(MessageEdit::Cut { start, end: Some(end) }))?;
            }
            Op::ModifyChat { index, value } => {
                let position = self.number(frame, index)?;
                let value = self.src(frame, value)?;
                if let Some(at) = self.chat.index(position) {
                    if let Some(row) = self.chat.messages.get_mut(at).filter(|row| row.writable) {
                        // The rows of a reply hold text.
                        let value = if self.buffered_output { Var::text(string_of(value, budget)?) } else { value };
                        let data = copy_value(&value.value, budget)?;
                        row.data = value;
                        self.emit(Effect::Message(MessageEdit::SetData { index: (self.chat.history_start + at) as f64, data }))?;
                    }
                }
            }
            Op::SystemPrompt { location, value } => {
                // `value + "\n\n"`.
                let mut value = self.src_string(frame, value)?;
                value.append(&literal("\n\n", budget)?)?;
                match location {
                    Location::Start => self.system[0].append(&value)?,
                    Location::HistoryEnd => self.system[1].append(&value)?,
                    Location::PromptEnd => self.system[2].append(&value)?,
                    // Another property of the prompt object, which nothing reads.
                    Location::Other => {}
                }
            }
            Op::Impersonate { role, value } => {
                let value = self.src(frame, value)?;
                if let Some(role) = role {
                    let chat_id = self.ids.next_id(budget)?;
                    let name = match role { MessageRole::User => "user", MessageRole::Char => "char" };
                    let data = copy_value(&value.value, budget)?;
                    self.chat.messages.push(Message { role: literal(name, budget)?, data: value, id: Some(chat_id.copy(budget)?), writable: true });
                    self.emit(Effect::Message(MessageEdit::Append { role: *role, data, chat_id }))?;
                }
            }
            Op::StopSending => frame.stop = true,
            Op::SendAiPrompt => frame.send_ai = true,
            Op::ExtractRegex { value, regex, flags, result, output } => {
                let value = self.src(frame, value)?;
                let regex = self.src(frame, regex)?;
                let flags = self.src(frame, flags)?;
                let found = self.exec(regex, flags, value)?;
                // `resultValue.replace(...)`.
                let format = receiver(self.src(frame, result)?)?;
                let extracted = text(&extract(&units(&format), found.as_deref(), &[], budget)?, budget)?;
                self.output_text(frame, output, extracted)?;
            }
            Op::LegacyExtract { value, regex, flags, result, output } => {
                let value = self.parse(frame, value)?;
                let found = match self.search_with(Var::text(regex.copy(budget)?), Var::text(flags.copy(budget)?), Var::text(value)) {
                    // `if (regexExecutor.lastOperationSkipped) break`.
                    Err(error) if stopped_search(&error) => return Ok(here),
                    found => found?,
                };
                // `regexResult[0]` of a failed match throws, and a missing group is the text `undefined`.
                if found.is_none() { return Err(type_error("trigger-extract-null")); }
                let undefined: Vec<u16> = "undefined".encode_utf16().collect();
                let extracted = text(&extract(&units(result), found.as_deref(), &undefined, budget)?, budget)?;
                self.set_text(frame, output, extracted)?;
            }
            Op::LastMessage { output } => {
                let value = stored_data(self.chat.messages.last(), budget)?;
                self.output(frame, output, value)?;
            }
            Op::MessageAt { index, output } => {
                let position = self.number(frame, index)?;
                let value = stored_data(self.chat.index(position).and_then(|at| self.chat.messages.get(at)), budget)?;
                self.output(frame, output, value)?;
            }
            Op::MessageCount { output } => {
                let count = count_text(self.chat.total(), budget)?;
                self.output_text(frame, output, count)?;
            }
            Op::Random { min, max, output } => {
                let min = self.number(frame, min)?;
                let max = self.number(frame, max)?;
                let drawn = self.rng.random()?;
                let value = number_to_text((drawn * (max - min + 1.0) + min).floor(), budget)?;
                self.output_text(frame, output, value)?;
            }
            Op::CharAt { source, index, output } => {
                let source = self.src(frame, source)?;
                let position = self.number(frame, index)?;
                // `source[index] ?? 'null'`.
                let key = number_key(position, budget)?;
                let found = property(&source.value, &key, budget)?;
                let Tried::Value(value) = self.property_value(found)? else { return Err(type_error("trigger-property-of-null")) };
                self.output(frame, output, value)?;
            }
            Op::CharCount { source, output } => {
                let source = self.src(frame, source)?;
                // `source.length.toString()`.
                let length = [b'l', b'e', b'n', b'g', b't', b'h'].map(u16::from);
                let count = match property(&source.value, &length, budget)? {
                    Property::Length(length) => count_text(length, budget)?,
                    Property::Value(value) => to_string(value, budget)?.ok_or_else(|| type_error("trigger-length"))?,
                    _ => return Err(type_error("trigger-length")),
                };
                self.output_text(frame, output, count)?;
            }
            Op::Case { source, upper, output } => {
                let source = receiver(self.src(frame, source)?)?;
                let mapped = case(&units(&source), *upper, budget)?;
                self.output_text(frame, output, mapped)?;
            }
            Op::SetCharAt { source, index, value, output } => {
                let source = self.src(frame, source)?;
                let position = self.number(frame, index)?;
                let value = self.src(frame, value)?;
                // `[...source]`: a string's code points or an array's elements; anything else is not iterable.
                let mut parts: Vec<Value> = match source.value {
                    Value::Text(source) => {
                        let mut parts = Vec::new();
                        for point in code_points(&units(&source)) { parts.push(Value::Text(text(point, budget)?)); }
                        parts
                    }
                    list @ Value::Array(_) => into_elements(list),
                    _ => return Err(type_error("trigger-not-iterable")),
                };
                if let Some(at) = number_index(position) {
                    budget.work(parts.len())?;
                    // Holes past the end join as empty strings.
                    if at < parts.len() { parts[at] = value.value; } else { parts.push(value.value); }
                }
                let empty = literal("", budget)?;
                let joined = join(&parts, &empty, budget)?.ok_or_else(|| type_error("trigger-join"))?;
                self.output_text(frame, output, joined)?;
            }
            Op::Split { source, delimiter, regex: true, output } => {
                let source = self.src(frame, source)?;
                let delimiter = string_of(self.src(frame, delimiter)?, budget)?;
                let parts = match caught(self.split_regex(&source, &delimiter))? {
                    Some(parts) => array(parts, budget)?,
                    None => array(vec![source.value], budget)?,
                };
                self.output_text(frame, output, stringify(&parts, budget)?)?;
            }
            Op::Split { source, delimiter, regex: false, output } => {
                let source = self.src(frame, source)?;
                let delimiter = self.src(frame, delimiter)?;
                let source = receiver(source)?;
                let delimiter = string_of(delimiter, budget)?;
                let parts = split(&units(&source), &units(&delimiter), budget)?;
                let json = stringify(&text_array(parts, budget)?, budget)?;
                self.output_text(frame, output, json)?;
            }
            Op::Join { var, delimiter, output } => {
                let joined = before(self.join(frame, var, delimiter))?;
                self.store(frame, output, joined, "")?;
            }
            Op::MakeArray { var } => {
                let name = self.parse(frame, var)?;
                if bracketed(&name, b'[', b']') { self.returned = true; } else { self.set_literal(frame, &name, "[]")?; }
            }
            Op::GetDisplay { output } => {
                let key = self.parse(frame, output)?;
                let value = match &self.shown {
                    None => return Err(invalid("trigger-display")),
                    Some(Var { value: Value::Undefined | Value::Null, .. }) => Var::text(literal("null", budget)?),
                    Some(shown) => shown.copy(budget)?,
                };
                self.set_var(frame, &key, value)?;
            }
            Op::SetDisplay { value } => {
                let value = self.src(frame, value)?;
                if self.shown.is_none() { return Err(invalid("trigger-display")); }
                self.shown = Some(value);
            }
            Op::GetRequest { index, field, output } => {
                let at = number_index(self.number(frame, index)?);
                let rows = self.request_rows()?;
                let found = match at.and_then(|at| rows.get(at)) {
                    Some(row) => row.get(field.as_bytes(), budget)?,
                    None => None,
                };
                let value = match found {
                    None | Some(Value::Null | Value::Undefined) => Value::Text(literal("null", budget)?),
                    Some(value) => copy_value(value, budget)?,
                };
                let value = self.vars.fresh(value);
                self.output(frame, output, value)?;
            }
            Op::SetRequest { index, field, value } => {
                let at = number_index(self.number(frame, index)?);
                let value = self.src(frame, value)?.value;
                let rows = self.request_rows()?;
                if *field == "role" && !matches!(&value, Value::Text(role)
                    if equals(role, "user") || equals(role, "assistant") || equals(role, "system")) {
                    return Ok(here);
                }
                match at.and_then(|at| rows.get_mut(at)) {
                    Some(row @ Value::Object(_)) => row.define(literal(field, budget)?, value, budget)?,
                    Some(Value::Array(_)) => {} // JSON.stringify omits named properties of an array.
                    _ => return Err(type_error("trigger-request-write")),
                }
            }
            Op::RequestLength { output } => {
                let length = self.request_rows()?.len();
                self.output_text(frame, output, count_text(length, budget)?)?;
            }
            Op::ArrayLength { var, output } => {
                let length = before(self.array_length(frame, var))?;
                self.store(frame, output, length, "0")?;
            }
            Op::ArrayGet { var, index, output } => {
                let value = before(self.array_get(frame, var, index))?;
                self.store(frame, output, value, "null")?;
            }
            Op::ArrayPush { var, value, front } => {
                let pushed = caught(self.array_edit(frame, var, |run, frame, list| {
                    let value = run.src(frame, value)?;
                    if !matches!(list, Value::Array(_)) { return Ok(None); }
                    let mut values = into_elements(list);
                    if *front { values.insert(0, value.value); } else { values.push(value.value); }
                    Ok(Some(values))
                }))?;
                self.array_write(frame, var, pushed.flatten())?;
            }
            Op::ArrayTake { var, output, front } => {
                if caught(self.array_take(frame, var, output, *front))? != Some(true) {
                    let name = self.parse(frame, var)?;
                    self.set_literal(frame, &name, "[]")?;
                    self.output_literal(frame, output, "null")?;
                }
            }
            Op::ArraySplice { var, start, item } => {
                let spliced = caught(self.array_edit(frame, var, |run, frame, list| {
                    let start = run.number(frame, start)?;
                    let item = run.src(frame, item)?;
                    if !matches!(list, Value::Array(_)) { return Ok(None); }
                    let mut values = into_elements(list);
                    let at = relative(start, values.len());
                    run.budget.work(values.len())?;
                    values.insert(at, item.value);
                    Ok(Some(values))
                }))?;
                self.array_write(frame, var, spliced.flatten())?;
            }
            Op::ArraySlice { var, start, end, output } => {
                let sliced = before(self.array_slice(frame, var, start, end))?;
                self.store(frame, output, sliced, "[]")?;
            }
            Op::ArrayIndexOf { var, value, output } => {
                let found = before(self.array_index_of(frame, var, value))?;
                self.store(frame, output, found, "-1")?;
            }
            Op::ArrayRemove { var, index } => {
                let removed = caught(self.array_edit(frame, var, |run, frame, list| {
                    let position = run.number(frame, index)?;
                    if !matches!(list, Value::Array(_)) { return Ok(None); }
                    let mut values = into_elements(list);
                    let at = relative(position, values.len());
                    if at < values.len() { values.remove(at); }
                    Ok(Some(values))
                }))?;
                self.array_write(frame, var, removed.flatten())?;
            }
            Op::ArraySet { var, index, value } => {
                let value = self.src(frame, value)?;
                let position = self.number(frame, index)?;
                // The `catch` is empty.
                if !position.is_nan() {
                    if let Some((name, json)) = caught(self.array_set(frame, var, position, value))?.flatten() { self.set_text(frame, &name, json)?; }
                }
            }
            Op::Concat { left, right, output } => {
                let left = self.src(frame, left)?;
                let right = self.src(frame, right)?;
                let joined = add(left, right, budget)?;
                self.output(frame, output, joined)?;
            }
            Op::LastByRole { role, output } => {
                let value = stored_data(self.chat.messages.iter().rev().find(|message| equals(&message.role, role)), budget)?;
                self.output(frame, output, value)?;
            }
            Op::FirstMessage { output } => {
                let value = self.first_message()?;
                self.output(frame, output, value)?;
            }
            Op::QuickSearch { value, depth, condition, output } => {
                let value = self.src(frame, value)?;
                let depth = self.number(frame, depth)?;
                if depth.is_nan() {
                    self.output_literal(frame, output, "0")?;
                } else {
                    let haystack = self.joined(0.0 - depth)?;
                    let found = self.search(condition.as_ref(), &haystack, value)?.unwrap_or(false);
                    self.output_literal(frame, output, if found { "1" } else { "0" })?;
                }
            }
            Op::RegexTest { value, regex, flags, output } => {
                // The `try` also catches the `SyntaxError` of a pattern JS rejects and the `TypeError` of a conversion.
                let found = caught(self.regex_test(frame, value, regex, flags))?.unwrap_or(false);
                self.output_literal(frame, output, if found { "1" } else { "0" })?;
            }
            Op::Calculate { expression, output } => {
                let result = before(self.calculate(frame, expression))?;
                self.store(frame, output, result, "0")?;
            }
            Op::ReplaceString { source, regex, result, replacement, flags, output } => {
                match caught(self.replace_string(frame, [source, regex, result, replacement, flags], output))? {
                    Some((key, replaced)) => self.set_text(frame, &key, replaced)?,
                    // The `catch` reads the source again and stores it as it is.
                    None => {
                        let value = self.src(frame, source)?;
                        self.output(frame, output, value)?;
                    }
                }
            }
            Op::GetNote { output } => {
                let note = risunest_records::author_note::resolve(self.chat.author_note_binding.as_ref(), Some(&self.chat.note), budget)?;
                let note = match note.unwrap_or(&Value::Undefined) {
                    Value::Undefined | Value::Null => Var::text(literal("", budget)?),
                    note => {
                        let note = copy_value(note, budget)?;
                        self.vars.fresh(note)
                    }
                };
                self.output(frame, output, note)?;
            }
            Op::SetNote { value } => {
                let value = self.src(frame, value)?;
                self.chat.note = copy_value(&value.value, budget)?;
                // The chat no longer reads a preset's note.
                self.chat.author_note_binding = None;
                self.emit(Effect::ChatField { field: literal("note", budget)?, value: value.value })?;
            }
            Op::ResetDict { var } => {
                let name = self.parse(frame, var)?;
                self.set_literal(frame, &name, "{}")?;
            }
            Op::DictGet { var, key, output } => {
                let value = before(self.dict_get(frame, var, key))?;
                self.store(frame, output, value, "null")?;
            }
            Op::DictSet { var, var_type, key, value } => self.dict_set(frame, var, *var_type, key, value)?,
            Op::DictDelete { var, var_type, key } => self.dict_delete(frame, var, *var_type, key)?,
            Op::DictHas { var, key, output } => {
                let has = before(self.dict_has(frame, var, key))?;
                self.store(frame, output, has, "0")?;
            }
            Op::DictSize { var, output } => {
                let size = before(self.dict_size(frame, var))?;
                self.store(frame, output, size, "0")?;
            }
            Op::DictKeys { var, values, output } => {
                match caught(self.dict_list(frame, var, *values))?.flatten() {
                    Some(json) => self.output_text(frame, output, json)?,
                    None => self.output_literal(frame, output, "[]")?,
                }
            }
            op @ (Op::ModifyLore { .. } | Op::GetLore { .. } | Op::LoreCount { .. } | Op::LoreEntry { .. } | Op::SetLoreActivation { .. }
                | Op::LoreIndexOf { .. } | Op::AllLore { .. } | Op::LoreByName { .. } | Op::LoreByIndex { .. } | Op::CreateLore { .. }
                | Op::ModifyLoreAt { .. } | Op::DeleteLoreAt { .. } | Op::SetLoreAlwaysActive { .. } | Op::GetDesc { .. } | Op::SetDesc { .. }
                | Op::GetPersona { .. } | Op::SetPersona { .. } | Op::GetGlobalNote { .. } | Op::SetGlobalNote { .. }) => self.record(frame, op)?,
            // Both fields are parsed before `effect.alertType` picks the call; the answer goes to the parsed `inputVar`.
            Op::ShowAlert { value, input, alert } => {
                let value = self.parse(frame, value)?;
                let input = self.parse(frame, input)?;
                let (waiting, call) = match alert {
                    Some(Alert::Normal) => (Waiting::Page, PageCall::Normal(Value::Text(value))),
                    Some(Alert::Error) => (Waiting::Page, PageCall::Error(Value::Text(value))),
                    Some(Alert::Input) => (Waiting::Dialog { output: input, parse: false }, PageCall::Input { message: Value::Text(value), default: None }),
                    Some(Alert::Select) => {
                        let options = split(&units(&value), &[0xA7], budget)?.into_iter().map(Value::Text).collect();
                        (Waiting::Dialog { output: input, parse: false }, PageCall::Select { options, display: Value::Undefined })
                    }
                    None => return Ok(here),
                };
                self.waiting = Some((waiting, HostRequest::Page(call)));
            }
            Op::Image { prompt, negative, output, v2 } => {
                let prompt = self.src_string(frame, prompt)?;
                let negative = self.src_string(frame, negative)?;
                let call = PageCall::Image { prompt, negative, orientation: None, options: None, v2: *v2 };
                self.waiting = Some((Waiting::Dialog { output: output.copy(budget)?, parse: *v2 }, HostRequest::Page(call)));
            }
            Op::Notice { value } => {
                let value = self.src(frame, value)?;
                self.waiting = Some((Waiting::Page, HostRequest::Page(PageCall::Normal(value.value))));
            }
            Op::AlertInput { display, output } => {
                let display = self.src(frame, display)?;
                self.waiting = Some((Waiting::Dialog { output: output.copy(budget)?, parse: true }, HostRequest::Page(PageCall::Input { message: display.value, default: None })));
            }
            Op::AlertSelect { display, value, output } => {
                let display = self.src(frame, display)?;
                let value = self.src(frame, value)?;
                let options = split(&units(&receiver(value)?), &[0x7C], budget)?.into_iter().map(Value::Text).collect();
                let call = PageCall::Select { options, display: display.value };
                self.waiting = Some((Waiting::Dialog { output: output.copy(budget)?, parse: true }, HostRequest::Page(call)));
            }
            Op::Wait { value } => {
                let seconds = self.number(frame, value)?;
                self.waiting = Some((Waiting::Page, HostRequest::Wait { milliseconds: timer_delay(seconds * 1000.0) }));
            }
            Op::Refresh { row } => {
                let row = match row { Some(row) => Some(copy_value(row, budget)?), None => None };
                self.refreshes.push(row);
            }
        }
        Ok(here)
    }

    /// `arr.join(delimiter)` in `v2JoinArrayVar`.
    fn join(&mut self, frame: &mut Frame, var: &Src, delimiter: &Src) -> Result<Tried<Var>, StageError> {
        let Some(list) = self.src_json(frame, var)? else { return Ok(Tried::Before) };
        let delimiter = self.src(frame, delimiter)?;
        Ok(match list {
            // `join` converts the delimiter, then each element.
            Value::Array(values) => match caught_string(delimiter, self.budget)? {
                Some(delimiter) => match join(values.as_slice(), &delimiter, self.budget)? {
                    Some(joined) => Tried::Value(Var::text(joined)),
                    None => Tried::After,
                },
                None => Tried::After,
            },
            _ => Tried::After,
        })
    }

    /// Only request-state operations can see this array, so keep it parsed across effects and preserve every field.
    fn request_rows(&mut self) -> Result<&mut [Value], StageError> {
        let data = &mut self.shown.as_mut().ok_or_else(|| invalid("trigger-request-data"))?.value;
        if let Value::Text(source) = data {
            *data = parse(source, self.budget)?.ok_or_else(|| invalid("trigger-request-data"))?;
        }
        match data {
            Value::Array(rows) => Ok(rows.as_mut_slice()),
            _ => Err(invalid("trigger-request-data")),
        }
    }

    /// `arr.length.toString()` in `v2GetArrayVarLength`.
    fn array_length(&mut self, frame: &mut Frame, var: &Text) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        let name = self.parse(frame, var)?;
        let Some(list) = self.parsed_var(frame, &name)? else { return Ok(Tried::Before) };
        let length = [b'l', b'e', b'n', b'g', b't', b'h'].map(u16::from);
        Ok(match property(&list, &length, budget)? {
            Property::Length(length) => Tried::Value(Var::text(count_text(length, budget)?)),
            Property::Value(value) => to_string(value, budget)?.map_or(Tried::After, |text| Tried::Value(Var::text(text))),
            _ => Tried::After,
        })
    }

    /// `arr[index] ?? 'null'` in `v2GetArrayVar`.
    fn array_get(&mut self, frame: &mut Frame, var: &Text, index: &Src) -> Result<Tried<Var>, StageError> {
        let name = self.parse(frame, var)?;
        let Some(list) = self.parsed_var(frame, &name)? else { return Ok(Tried::Before) };
        let position = self.number(frame, index)?;
        let key = number_key(position, self.budget)?;
        let found = property(&list, &key, self.budget)?;
        self.property_value(found)
    }

    /// The `try` of the array effects that write the array back: `varName`, `JSON.parse(getVar(varName))` and `edit`, or
    /// `None` where the `catch` runs.
    fn array_edit(&mut self, frame: &mut Frame, var: &Text, edit: impl FnOnce(&mut Self, &mut Frame, Value) -> Caught<Vec<Value>>)
        -> Caught<(Text, Text)> {
        let name = self.parse(frame, var)?;
        let Some(list) = self.parsed_var(frame, &name)? else { return Ok(None) };
        let Some(values) = edit(self, frame, list)? else { return Ok(None) };
        let json = stringify(&array(values, self.budget)?, self.budget)?;
        Ok(Some((name, json)))
    }

    /// `setVar(varName, JSON.stringify(arr))` at the end of the `try`, or the `catch`'s `setVar(varName, '[]')`.
    fn array_write(&mut self, frame: &mut Frame, var: &Text, written: Option<(Text, Text)>) -> Result<(), StageError> {
        match written {
            Some((name, json)) => self.set_text(frame, &name, json),
            None => {
                let name = self.parse(frame, var)?;
                self.set_literal(frame, &name, "[]")
            }
        }
    }

    /// The `try` of `v2PopArrayVar` and `v2ShiftArrayVar`; `false` where the `catch` runs.
    fn array_take(&mut self, frame: &mut Frame, var: &Text, output: &Text, front: bool) -> Result<bool, StageError> {
        let budget = self.budget;
        let name = self.parse(frame, var)?;
        let Some(list) = self.parsed_var(frame, &name)? else { return Ok(false) };
        // `setVar(risuChatParser(outputVar), arr.pop() ...)` parses the name before the call throws.
        let key = self.parse(frame, output)?;
        if !matches!(list, Value::Array(_)) { return Ok(false); }
        let mut values = into_elements(list);
        let item = if front { (!values.is_empty()).then(|| values.remove(0)) } else { values.pop() };
        // `arr.pop() ?? 'null'`.
        let item = match item {
            None | Some(Value::Null) => Var::text(literal("null", budget)?),
            Some(item) => self.vars.fresh(item),
        };
        self.set_var(frame, &key, item)?;
        let json = stringify(&array(values, budget)?, budget)?;
        self.set_text(frame, &name, json)?;
        Ok(true)
    }

    /// `arr.slice(start, end)` in `v2SliceArrayVar`.
    fn array_slice(&mut self, frame: &mut Frame, var: &Text, start: &Src, end: &Src) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        let name = self.parse(frame, var)?;
        let Some(list) = self.parsed_var(frame, &name)? else { return Ok(Tried::Before) };
        let start = self.number(frame, start)?;
        let end = self.number(frame, end)?;
        Ok(match list {
            Value::Array(_) => {
                let values = into_elements(list);
                let (from, to) = (relative(start, values.len()), relative(end, values.len()));
                let values = values.into_iter().skip(from).take(to.saturating_sub(from)).collect();
                Tried::Value(Var::text(stringify(&array(values, budget)?, budget)?))
            }
            Value::Text(source) => {
                let source = units(&source);
                let (from, to) = (relative(start, source.len()), relative(end, source.len()));
                let part = text(&source[from..to.max(from)], budget)?;
                Tried::Value(Var::text(stringify(&Value::Text(part), budget)?))
            }
            _ => Tried::After,
        })
    }

    /// `arr.indexOf(value).toString()` in `v2GetIndexOfValueInArrayVar`.
    fn array_index_of(&mut self, frame: &mut Frame, var: &Text, value: &Src) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        let name = self.parse(frame, var)?;
        let Some(list) = self.parsed_var(frame, &name)? else { return Ok(Tried::Before) };
        let value = self.src(frame, value)?;
        let at = match &list {
            Value::Array(values) => values.as_slice().iter().position(|item| strict(item, &value.value)),
            // `String.prototype.indexOf` converts its argument.
            Value::Text(source) => match caught_string(value, budget)? {
                Some(value) => index_of(&units(source), &units(&value)),
                None => return Ok(Tried::After),
            },
            _ => return Ok(Tried::After),
        };
        Ok(Tried::Value(Var::text(match at { Some(at) => count_text(at, budget)?, None => literal("-1", budget)? })))
    }

    /// The `try` of `v2SetArrayVar`: `arr[index] = value`, or `None` where it throws.
    fn array_set(&mut self, frame: &mut Frame, var: &Text, position: f64, value: Var) -> Caught<(Text, Text)> {
        let budget = self.budget;
        let name = self.parse(frame, var)?;
        let json = match self.parsed_var(frame, &name)? {
            Some(list @ Value::Array(_)) => {
                let mut values = into_elements(list);
                // Any other key is a property `JSON.stringify` leaves out.
                if let Some(at) = number_index(position) { set_element(&mut values, at, value.value, budget)?; }
                stringify(&array(values, budget)?, budget)?
            }
            Some(mut object @ Value::Object(_)) => {
                let key = text(&number_key(position, budget)?, budget)?;
                object.define(key, value.value, budget)?;
                stringify(&object, budget)?
            }
            // A property write on null or a primitive throws in strict mode.
            _ => return Ok(None),
        };
        Ok(Some((name, json)))
    }

    /// The `try` of `v2RegexTest`, which also reads its arguments.
    fn regex_test(&mut self, frame: &mut Frame, value: &Src, regex: &Src, flags: &Src) -> Result<bool, StageError> {
        let value = self.src(frame, value)?;
        let regex = self.src(frame, regex)?;
        let flags = self.src(frame, flags)?;
        Ok(self.exec(regex, flags, value)?.is_some())
    }

    /// The `try` of `v2ReplaceString`: its source, regex, result, replacement and flags in that order, the replacement,
    /// then the parsed output name.
    fn replace_string(&mut self, frame: &mut Frame, sources: [&Src; 5], output: &Text) -> Result<(Text, Text), StageError> {
        let [source, regex, result, replacement, flags] = sources;
        let value = self.src(frame, source)?;
        let regex = self.src(frame, regex)?;
        let format = self.src(frame, result)?;
        let replacement = self.src(frame, replacement)?;
        let flags = self.src(frame, flags)?;
        let replaced = self.replace(value, regex, flags, &format, &replacement)?;
        Ok((self.parse(frame, output)?, replaced))
    }

    /// `dict[key] ?? 'null'` in `v2GetDictVar`.
    fn dict_get(&mut self, frame: &mut Frame, var: &Src, key: &Src) -> Result<Tried<Var>, StageError> {
        let Some(dict) = self.src_json(frame, var)? else { return Ok(Tried::Before) };
        // `dict[key]` converts the key after the output name is parsed.
        let Some(key) = self.key(frame, key)? else { return Ok(Tried::After) };
        let found = property(&dict, &key, self.budget)?;
        self.property_value(found)
    }

    /// `Object.hasOwn(dict, key)` in `v2HasDictKey`.
    fn dict_has(&mut self, frame: &mut Frame, var: &Src, key: &Src) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        let Some(dict) = self.src_json(frame, var)? else { return Ok(Tried::Before) };
        let Some(key) = self.key(frame, key)? else { return Ok(Tried::After) };
        Ok(match has_own(&dict, &key, budget)? {
            Some(has) => Tried::Value(Var::text(literal(if has { "1" } else { "0" }, budget)?)),
            None => Tried::After,
        })
    }

    /// `Object.keys(dict).length` in `v2GetDictSize`.
    fn dict_size(&mut self, frame: &mut Frame, var: &Src) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        let Some(dict) = self.src_json(frame, var)? else { return Ok(Tried::Before) };
        Ok(match own_entries(&dict, budget)? {
            Some(entries) => Tried::Value(Var::text(count_text(entries.len(), budget)?)),
            None => Tried::After,
        })
    }

    /// `Object.keys(dict)` or `Object.values(dict)` as JSON, or `None` where the `catch` runs.
    fn dict_list(&mut self, frame: &mut Frame, var: &Src, values: bool) -> Caught<Text> {
        let budget = self.budget;
        let Some(dict) = self.src_json(frame, var)? else { return Ok(None) };
        let Some(entries) = own_entries(&dict, budget)? else { return Ok(None) };
        let items = entries.into_iter().map(|(key, value)| if values { value } else { Value::Text(key) }).collect();
        Ok(Some(stringify(&array(items, budget)?, budget)?))
    }

    /// `calcString(expression).toString()` in `v2Calculate`, after each `$name` became `parseFloat(getVar(name))`;
    /// `After` where `toString` throws on an undefined result.
    fn calculate(&mut self, frame: &mut Frame, expression: &Src) -> Result<Tried<Var>, StageError> {
        let budget = self.budget;
        // `expression.replace(...)`: any other value has no such method.
        let expression = units(&receiver(self.src(frame, expression)?)?);
        let word = |unit: u16| unit == u16::from(b'_') || (unit < 128 && (unit as u8).is_ascii_alphanumeric());
        let mut replaced = Vec::with_capacity(expression.len());
        let mut at = 0;
        while at < expression.len() {
            budget.work(1)?;
            if expression[at] == u16::from(b'$') && expression.get(at + 1).copied().is_some_and(word) {
                let end = (at + 1..expression.len()).find(|end| !word(expression[*end])).unwrap_or(expression.len());
                let value = self.get_var(frame, &text(&expression[at + 1..end], budget)?)?;
                let value = units(&string_of(value, budget)?);
                budget.work(value.len())?;
                let parsed = parse_float(&value);
                replaced.extend(units(&if parsed.is_nan() { literal("0", budget)? } else { number_to_text(parsed, budget)? }));
                at = end;
            } else {
                replaced.push(expression[at]);
                at += 1;
            }
        }
        // Like calcString, resolve @name when each parenthesized expression is evaluated.
        match self.processor.calc_string(&replaced, budget)? {
            Some(result) => Ok(Tried::Value(Var::text(result))),
            None => Ok(Tried::After),
        }
    }

    /// `char.firstMessage` or `char.alternateGreetings[chat.fmIndex]`, copied as stored. `fmIndex` reads as a number
    /// (text and booleans through ToNumber), and `alternateGreetings` as a list, a nullish one empty as activation
    /// leaves it.
    fn first_message(&mut self) -> Result<Var, StageError> {
        let budget = self.budget;
        let index = self.input.first_message_index.stored_number(budget)?;
        if index == Some(-1.0) {
            let message = copy_value(&self.input.first_message, budget)?;
            return Ok(self.vars.fresh(message));
        }
        // An array or object `fmIndex` is a key no list holds.
        let Some(index) = index else { return Ok(Var { value: Value::Undefined, id: 0 }) };
        let greetings = match &self.input.alternate_greetings {
            greetings @ Value::Array(_) => greetings,
            _ => return Ok(Var { value: Value::Undefined, id: 0 }),
        };
        // `String(fmIndex)` as the property key.
        let key = number_key(index, budget)?;
        Ok(match property(greetings, &key, budget)? {
            Property::Value(value) => {
                let value = copy_value(value, budget)?;
                self.vars.fresh(value)
            }
            _ => Var { value: Value::Undefined, id: 0 },
        })
    }

    fn dict_set(&mut self, frame: &mut Frame, var: &Text, var_type: VarType, key_src: &Src, value_src: &Src) -> Result<(), StageError> {
        let budget = self.budget;
        if caught(self.dict_set_try(frame, var, var_type, key_src, value_src))? == Some(true) || var_type != VarType::Var { return Ok(()); }
        // The `catch` reads both again, and its own key conversion is not caught.
        let value = self.src(frame, value_src)?;
        let key = self.src_string(frame, key_src)?;
        let mut dict = Value::Object(OwnedVec::new(budget)?);
        set_member(&mut dict, key, value.value, budget)?;
        let json = stringify(&dict, budget)?;
        let name = self.parse(frame, var)?;
        self.set_text(frame, &name, json)
    }

    /// The `try` of `v2SetDictVar`: `true` once it wrote the variable or returned for a `value` one.
    fn dict_set_try(&mut self, frame: &mut Frame, var: &Text, var_type: VarType, key_src: &Src, value_src: &Src) -> Result<bool, StageError> {
        let budget = self.budget;
        let value = self.src(frame, value_src)?;
        let key = self.src(frame, key_src)?;
        if var_type == VarType::Value { return Ok(true); }
        let name = self.parse(frame, var)?;
        let mut dict = match self.parsed_var(frame, &name)? {
            Some(dict @ (Value::Object(_) | Value::Array(_))) => dict,
            // A property write on null or a primitive throws in strict mode.
            Some(_) | None => return Ok(false),
        };
        // `dict[key] = value` converts the key first.
        let Some(key) = caught_string(key, budget)? else { return Ok(false) };
        if matches!(dict, Value::Array(_)) {
            let key = units(&key);
            let mut values = into_elements(dict);
            if let Some(at) = key_index(&key) {
                set_element(&mut values, at, value.value, budget)?;
            } else if key.iter().copied().eq("length".encode_utf16()) {
                // Any other length throws.
                let length = caught(number_of(&value.value, budget).map_err(StageError::from))?.unwrap_or(f64::NAN);
                if length.fract() != 0.0 || !(0.0..4_294_967_296.0).contains(&length) { return Ok(false); }
                values.truncate(length as usize);
                if let Some(last) = (length as usize).checked_sub(1).filter(|last| *last >= values.len()) {
                    set_element(&mut values, last, Value::Null, budget)?;
                }
            }
            dict = array(values, budget)?;
        } else {
            set_member(&mut dict, key, value.value, budget)?;
        }
        let json = stringify(&dict, budget)?;
        let name = self.parse(frame, var)?;
        self.set_text(frame, &name, json)?;
        Ok(true)
    }

    fn dict_delete(&mut self, frame: &mut Frame, var: &Text, var_type: VarType, key: &Src) -> Result<(), StageError> {
        if var_type == VarType::Value { return Ok(()); }
        match caught(self.dict_delete_try(frame, var, key))?.flatten() {
            Some(dict) => {
                let json = stringify(&dict, self.budget)?;
                let name = self.parse(frame, var)?;
                self.set_text(frame, &name, json)
            }
            None if var_type == VarType::Var => {
                let name = self.parse(frame, var)?;
                self.set_literal(frame, &name, "{}")
            }
            None => Ok(()),
        }
    }

    /// The `try` of `v2DeleteDictKey` up to `delete dict[key]`, or `None` where the `catch` runs.
    fn dict_delete_try(&mut self, frame: &mut Frame, var: &Text, key: &Src) -> Caught<Value> {
        let budget = self.budget;
        let name = self.parse(frame, var)?;
        match self.parsed_var(frame, &name)? {
            Some(mut list @ Value::Array(_)) => {
                let Some(key) = self.key(frame, key)? else { return Ok(None) };
                // The hole an element leaves reads as null, and `length` cannot be deleted.
                if key.iter().copied().eq("length".encode_utf16()) { return Ok(None); }
                if let (Value::Array(values), Some(at)) = (&mut list, key_index(&key)) {
                    if let Some(element) = values.as_mut_slice().get_mut(at) { *element = Value::Null; }
                }
                Ok(Some(list))
            }
            Some(Value::Object(mut entries)) => {
                let Some(key) = self.key(frame, key)? else { return Ok(None) };
                let mut kept = OwnedVec::new(budget)?;
                for (name, value) in entries.as_mut_slice().iter_mut() {
                    budget.work(1)?;
                    if name.len_units() == key.len() && name.units().eq(key.iter().copied()) { continue; }
                    kept.push((name.copy(budget)?, std::mem::replace(value, Value::Null)))?;
                }
                Ok(Some(Value::Object(kept)))
            }
            // `delete null[key]` throws once the key is read.
            Some(Value::Null) => {
                self.src(frame, key)?;
                Ok(None)
            }
            // A string's own properties cannot be deleted; a number or a boolean has none.
            Some(value) => {
                let Some(key) = self.key(frame, key)? else { return Ok(None) };
                Ok((has_own(&value, &key, budget)? == Some(false)).then_some(value))
            }
            None => Ok(None),
        }
    }
}

/// `values[at] = value`; the elements it skips are holes, which `JSON.stringify` writes as null.
fn set_element(values: &mut Vec<Value>, at: usize, value: Value, budget: &Budget) -> Result<(), StageError> {
    budget.work(at.saturating_sub(values.len()))?;
    while values.len() <= at { values.push(Value::Null); }
    values[at] = value;
    Ok(())
}

/// `object[key] = value`, which defines no property for `__proto__` unless the object already holds one.
fn set_member(object: &mut Value, key: Text, value: Value, budget: &Budget) -> Result<(), StageError> {
    let name = units(&key);
    if name.iter().copied().eq("__proto__".encode_utf16()) && has_own(object, &name, budget)? != Some(true) { return Ok(()); }
    Ok(object.define(key, value, budget)?)
}

/// `message?.data ?? 'null'`, as written.
fn stored_data(message: Option<&Message>, budget: &Budget) -> Result<Var, StageError> {
    Ok(match message {
        Some(message) if !matches!(message.data.value, Value::Undefined | Value::Null) => message.data.copy(budget)?,
        _ => Var::text(literal("null", budget)?),
    })
}

/// The `v2ExtractRegex` result: `$n` from the groups, then `$&` with the match as a replacement pattern, then `$$`
/// (`:2137-2150`). `groups` is `None` when nothing matched; a group that did not match is `missing`, which `extractRegex`
/// writes as `undefined` (`:1700-1703`).
fn extract(format: &[u16], groups: Option<&[Option<Vec<u16>>]>, missing: &[u16], budget: &Budget) -> Result<Vec<u16>, StageError> {
    budget.work(format.len().saturating_mul(3))?;
    let dollar = u16::from(b'$');
    let digit = |unit: u16| (u16::from(b'0')..=u16::from(b'9')).contains(&unit);
    // `.replace(/\$[0-9]+/g, m => res[Number(m.slice(1))] || '')`.
    let mut first = Vec::with_capacity(format.len());
    let mut at = 0;
    while at < format.len() {
        if format[at] == dollar && format.get(at + 1).copied().is_some_and(digit) {
            let mut end = at + 1;
            let mut number: u64 = 0;
            while end < format.len() && digit(format[end]) {
                number = number.saturating_mul(10).saturating_add(u64::from(format[end] - u16::from(b'0')));
                end += 1;
            }
            match groups.and_then(|groups| usize::try_from(number).ok().and_then(|number| groups.get(number))) {
                Some(Some(group)) => first.extend_from_slice(group),
                _ => first.extend_from_slice(missing),
            }
            at = end;
        } else {
            first.push(format[at]);
            at += 1;
        }
    }
    // `.replace(/\$&/g, res[0] || '')`: the replacement is a pattern, so its `$$`, `$&`, `` $` `` and `$'` expand.
    let whole: &[u16] = match groups { Some(groups) => groups.first().and_then(Option::as_deref).unwrap_or(&[]), None => &[] };
    let ampersand = u16::from(b'&');
    let mut second = Vec::with_capacity(first.len());
    let mut at = 0;
    while at < first.len() {
        if first[at] == dollar && first.get(at + 1) == Some(&ampersand) {
            let expanded = substitute(whole, &[dollar, ampersand], &first, at, budget)?;
            if second.len().saturating_add(expanded.len()) > budget.limits().max_text_units { return Err(Error::Limit("text-units").into()); }
            second.extend(expanded);
            at += 2;
        } else {
            second.push(first[at]);
            at += 1;
        }
    }
    // `.replace(/\$\$/g, '$')`.
    let mut third = Vec::with_capacity(second.len());
    let mut at = 0;
    while at < second.len() {
        third.push(second[at]);
        at += if second[at] == dollar && second.get(at + 1) == Some(&dollar) { 2 } else { 1 };
    }
    Ok(third)
}

/// The callback `v2ReplaceString` gives `replaceRegexMatches` (`:2939-2958`). `groups` is the match, then its captures
/// and, when the pattern names a group, the offset `args.slice(1, -2)` keeps; each is `None` where `|| ''` gives up.
fn piece(groups: &[Option<Vec<u16>>], format: &Var, replacement: &Var, budget: &Budget) -> Result<Value, StageError> {
    // `resultFormat.match(...)`: any other value has no such method.
    let Value::Text(format) = &format.value else { return Err(type_error("trigger-string-method")) };
    let format = units(format);
    let digit = |unit: &u16| (u16::from(b'0')..=u16::from(b'9')).contains(unit);
    let whole: &[u16] = groups.first().and_then(Option::as_deref).unwrap_or(&[]);
    // `/^\$(\d+)$/`: `$0` is the replacement as it is, and a matched group is replaced inside the match.
    if format.len() > 1 && format[0] == u16::from(b'$') && format[1..].iter().all(digit) {
        let index = format[1..].iter().fold(0u64, |number, unit| number.saturating_mul(10).saturating_add(u64::from(unit - u16::from(b'0'))));
        if index == 0 { return Ok(copy_value(&replacement.value, budget)?); }
        let target = usize::try_from(index).ok().and_then(|index| groups.get(index)).and_then(Option::as_deref).filter(|target| !target.is_empty());
        if let Some(target) = target {
            // `match.replace(targetGroup, replacement)` converts the replacement and expands its `$` patterns.
            let template = units(&replacement.value.to_text(budget)?);
            let replaced = match index_of(whole, target) {
                Some(at) => {
                    let mut replaced = whole[..at].to_vec();
                    replaced.extend(substitute(&template, target, whole, at, budget)?);
                    replaced.extend_from_slice(&whole[at + target.len()..]);
                    replaced
                }
                None => whole.to_vec(),
            };
            return Ok(Value::Text(text(&replaced, budget)?));
        }
    }
    Ok(Value::Text(text(&extract(&format, Some(groups), &[], budget)?, budget)?))
}

/// `GetSubstitution` without captures: `$$`, `$&`, `` $` `` and `$'` expand, and any other `$` stays.
pub(crate) fn substitute(template: &[u16], matched: &[u16], string: &[u16], position: usize, budget: &Budget) -> Result<Vec<u16>, StageError> {
    let dollar = u16::from(b'$');
    let mut output = Vec::with_capacity(template.len());
    let mut at = 0;
    while at < template.len() {
        let next = if template[at] == dollar { template.get(at + 1).copied() } else { None };
        let part: Option<&[u16]> = match next {
            Some(unit) if unit == dollar => Some(&template[at..at + 1]),
            Some(unit) if unit == u16::from(b'&') => Some(matched),
            Some(unit) if unit == u16::from(b'`') => Some(&string[..position]),
            Some(unit) if unit == u16::from(b'\'') => Some(&string[(position + matched.len()).min(string.len())..]),
            _ => None,
        };
        match part {
            Some(part) => {
                budget.work(part.len())?;
                if output.len().saturating_add(part.len()) > budget.limits().max_text_units { return Err(Error::Limit("text-units").into()); }
                output.extend_from_slice(part);
                at += 2;
            }
            None => {
                output.push(template[at]);
                at += 1;
            }
        }
    }
    Ok(output)
}

/// `char.globalLore = char.globalLore ?? []`, the array the lorebook effects read; a `globalLore` that is no array throws.
fn lore<'r>(records: &'r mut Records, budget: &Budget) -> Result<&'r mut OwnedVec<Value>, StageError> {
    if matches!(records.lore, Value::Null | Value::Undefined) { records.lore = Value::Array(OwnedVec::new(budget)?); }
    match &mut records.lore {
        Value::Array(values) => Ok(values),
        _ => Err(type_error("trigger-lorebook")),
    }
}

/// `char.globalLore.findIndex((v) => v[0] === target)`: a nullish entry throws.
fn find_lore(lore: &[Value], target: &Value, budget: &Budget) -> Result<Option<usize>, StageError> {
    for (at, entry) in lore.iter().enumerate() {
        let found = match property(entry, &[u16::from(b'0')], budget)? {
            Property::Throws => return Err(type_error("trigger-lorebook-entry")),
            Property::Value(value) => strict(value, target),
            Property::Unit(unit) => matches!(target, Value::Text(target) if target.len_units() == 1 && target.units().next() == Some(unit)),
            Property::Missing | Property::Length(_) | Property::Other => matches!(target, Value::Undefined),
        };
        if found { return Ok(Some(at)); }
    }
    Ok(None)
}

/// `entry && entry[key] !== undefined`: the property when it holds.
fn member<'v>(entry: &'v Value, key: &str, budget: &Budget) -> Result<Option<&'v Value>, StageError> {
    if !entry.truthy() { return Ok(None); }
    let key: Vec<u16> = key.encode_utf16().collect();
    Ok(match property(entry, &key, budget)? {
        Property::Value(Value::Undefined) => None,
        Property::Value(value) => Some(value),
        _ => None,
    })
}

/// `entry[key] = value` in strict mode: an array takes an index, holes before it, an object any key, and any other value
/// throws. A named property of an array is not kept, as `JSON.stringify` would drop it.
fn set_entry(entry: &mut Value, key: &str, value: Value, budget: &Budget) -> Result<(), StageError> {
    budget.work(1)?;
    match entry {
        Value::Array(values) => {
            let units: Vec<u16> = key.encode_utf16().collect();
            let Some(index) = crate::js::key_index(&units) else { return Ok(()) };
            if let Some(slot) = values.as_mut_slice().get_mut(index) {
                *slot = value;
                return Ok(());
            }
            budget.work(index - values.as_slice().len())?;
            while values.as_slice().len() < index { values.push(Value::Undefined)?; }
            values.push(value)?;
        }
        Value::Object(_) => entry.define(literal(key, budget)?, value, budget)?,
        _ => return Err(type_error("trigger-lorebook-entry")),
    }
    Ok(())
}

/// Whether a limit of the pattern engine stopped a search, as the regex timeout stops one in TS.
fn stopped_search(error: &StageError) -> bool { matches!(error, StageError::Limit(name) if name.starts_with("regex-")) }

/// `value.replace(/{{slot}}/g, replacement)`: every `{{slot}}`, the replacement's `$` patterns expanded.
fn slot(value: &Text, replacement: &Text, budget: &Budget) -> Result<Text, StageError> {
    let source = units(value);
    let replacement = units(replacement);
    let pattern: Vec<u16> = "{{slot}}".encode_utf16().collect();
    budget.work(source.len())?;
    let (mut output, mut end) = (Vec::new(), 0);
    while let Some(found) = index_of(&source[end..], &pattern) {
        let position = end + found;
        output.extend_from_slice(&source[end..position]);
        output.extend(substitute(&replacement, &pattern, &source, position, budget)?);
        end = position + pattern.len();
    }
    output.extend_from_slice(&source[end..]);
    Ok(text(&output, budget)?)
}

/// The pattern and flags of a `regex` delimiter: `/^\/(.+)\/([gimuy]*)$/`, or the whole text without flags. Every split
/// matches at one position at a time, as `y` does, so a single `y` adds nothing.
fn split_pattern(delimiter: &Text, budget: &Budget) -> Result<(Text, Text), StageError> {
    let source = units(delimiter);
    budget.work(source.len())?;
    let slash = u16::from(b'/');
    let last = source.iter().rposition(|&unit| unit == slash).filter(|&last| last > 1 && source[0] == slash);
    if let Some(last) = last {
        let (pattern, flags) = (&source[1..last], &source[last + 1..]);
        let one_line = !pattern.iter().any(|unit| matches!(unit, 0xA | 0xD | 0x2028 | 0x2029));
        if one_line && flags.iter().all(|unit| b"gimuy".map(u16::from).contains(unit)) {
            let sticky = u16::from(b'y');
            let flags = if flags.iter().filter(|&&unit| unit == sticky).count() == 1 {
                flags.iter().copied().filter(|&unit| unit != sticky).collect()
            } else { flags.to_vec() };
            return Ok((text(pattern, budget)?, text(&flags, budget)?));
        }
    }
    Ok((delimiter.copy(budget)?, literal("", budget)?))
}

/// `AdvanceStringIndex`: one code unit, or a whole surrogate pair under the `u` and `v` flags.
fn advance(source: &[u16], index: usize, unicode: bool) -> usize {
    let pair = unicode && source.get(index).is_some_and(|unit| (0xD800..0xDC00).contains(unit))
        && source.get(index + 1).is_some_and(|unit| (0xDC00..0xE000).contains(unit));
    index + if pair { 2 } else { 1 }
}
