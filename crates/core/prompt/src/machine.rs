//! The sans-IO preparation machine.
//!
//! [`PromptMachine`] builds the prompt array `sendChatInternal` builds (`src/ts/process/index.svelte.ts`) from stored
//! records and the stages of `ir::stage`, up to the array `requestChatData` receives: CBS escapes stay in place, as
//! they do until `risuUnescape` runs in the request stage. Every host callback a stage reaches comes out of
//! [`PromptMachine::start`] or [`PromptMachine::resume`] as [`Step::NeedsHost`], and the owner answers it with
//! [`PromptMachine::resume`]; the Lua `editRequest` listeners are the machine's own host request.
//!
//! The conversation holds either the complete history or a suffix window. Inputs this stage does not prepare
//! natively yet are refused as `StageError::Unsupported(name)`, including group chats.

use crate::breakdown::{self, Parts, PromptSource};
use crate::{accounting, examples, history, items, notes, placement::Placement};
use risunest_ir::chat::{Multimodal, MultimodalData, PromptMessage, Role};
use risunest_ir::history::{HistoryRef, PreparedHistory, PreparedWriter};
use risunest_ir::stage::{
    ConversationRead, Effect, HostReply, HostRequest, LoreOutput, LoreSelector, LuaMode, LuaReply, LuaTrigger, LuaView, MemoryInput, MemoryOutput,
    MemoryStage, MessageEdit, ScriptRequest, ScriptRunner, SimilaritySearch, StageError, Step, TextContext, TextProcessor, TokenCounter, TokenInput, TriggerMode,
    TriggerOutput, TriggerRequest, TriggerRunner,
};
use risunest_ir::writes::same_name;
use risunest_ir::{Budget, Charge, OwnedVec, Text, Value};
use risunest_records::character::Character;
use risunest_records::conversation::Conversation;
use risunest_records::history::History;
use risunest_records::preset::Preset;
use risunest_records::modules::SelectedModules;
use risunest_records::root::{copy, Fields, Root};
use risunest_records::settings::Settings;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

/// An immutable list captured with the other prompt records. Only a list macro enumerates the full set.
pub trait PromptAssetList: std::fmt::Debug + Send + Sync {
    /// The first exact match in stored order. A missing path on a matching row is the empty string.
    fn path(&self, name: &[u16], budget: &Budget) -> Result<Option<Text>, StageError>;
    fn read(&self, visit: &mut dyn FnMut(&Value) -> bool) -> Result<(), StageError>;
}

pub type PromptAssets = Arc<HashMap<String, Arc<dyn PromptAssetList>>>;

pub fn pinned_assets<'a>(assets: &'a PromptAssets, value: Option<&Value>, budget: &Budget)
    -> Result<Option<&'a Arc<dyn PromptAssetList>>, StageError> {
    let Some(value @ Value::Object(_)) = value else { return Ok(None) };
    let Some(Value::Text(id)) = value.get(b"pinnedAssets", budget)? else { return Ok(None) };
    Ok(id.as_unicode().and_then(|id| assets.get(id)))
}

/// The stored records one send reads.
#[derive(Debug)]
pub struct PromptInput {
    pub assets: PromptAssets,
    /// An immutable source for the complete visible history, including fields omitted from prompt rows.
    pub history: Option<HistoryRef>,
    /// The stored root record.
    pub root: Value,
    /// The preset the send uses, as stored; `None` when the root selects none.
    pub preset: Option<Value>,
    /// The selected character.
    pub character: Value,
    /// The selected conversation and its history rows after initial ID assignment.
    pub conversation: Value,
    /// The absolute index of the first window row. `None` is the complete conversation path.
    pub history_start: Option<usize>,
    /// The history window stopped when it encountered an `allBefore` row.
    pub history_ended_at_all_before: bool,
    /// Include the system instruction used by a compatible API Continue.
    pub continue_instruction: bool,
}

/// The stages a send runs through, each built over the same records.
pub struct PromptStages {
    /// CBS (`risuChatParser`) for the selected character and conversation.
    pub text: Box<dyn TextProcessor + Send>,
    /// `processScriptFull` in `editprocess` mode. Scripts that inject share `text` so later rules see the edit.
    pub scripts: Box<dyn ScriptRunner + Send>,
    /// The character's additional information search, only for a nonempty `additionalText`.
    pub additional: Option<Box<dyn SimilaritySearch + Send>>,
    pub lore: Box<dyn LoreSelector + Send>,
    /// The character triggers; the machine runs the `start` trigger.
    pub triggers: Box<dyn TriggerRunner + Send>,
    /// The memory mode the settings select; called only when the character uses memory.
    pub memory: Box<dyn MemoryStage + Send>,
    /// `tokenizeChat` under the active tokenizer, with the accounting of [`accounting::message_accounting`].
    pub tokens: Box<dyn TokenCounter + Send>,
}

/// A prepared prompt.
#[derive(Debug)]
pub struct PromptOutput {
    /// The final prompt array, with CBS escapes still in place.
    pub messages: Vec<PromptMessage>,
    /// `promptInfo.promptText` after its own Lua listeners, absent unless both settings are on.
    pub prompt_text: Option<Value>,
    /// `generationInfo.inputTokens`: the rechecked total.
    pub input_tokens: f64,
    /// `generationInfo.outputTokens`: `maxResponse`, lowered to what the context leaves.
    pub output_tokens: f64,
    /// `maxTokens` of the request: `maxResponse` as set.
    pub max_tokens: f64,
    pub max_context: f64,
    /// `generationInfo.tokenBreakdown`: the input tokens of each part of the prompt, in the order TS adds them.
    pub token_breakdown: Vec<(PromptSource, f64)>,
    /// `biases`: the stored and character biases with their CBS evaluated.
    pub biases: Vec<(Text, f64)>,
    /// Conversation and variable changes in the order TS makes them, `lastMemory` among them.
    pub effects: Vec<Effect>,
}

/// Why a send stops before its request.
#[derive(Debug, PartialEq)]
pub enum PromptFailure {
    /// `language.errors.toomuchtoken` with `Required Tokens: {required_tokens}`, raised while trimming or, with
    /// `recheck`, at the final token recheck.
    ContextLimit { required_tokens: f64, recheck: bool },
    /// The memory stage's error, which TS raises through `throwError`.
    Memory(Text),
    /// The `start` trigger stopped the send.
    StopSending,
    /// An input the machine does not prepare, produced by a stage or found after a host request TS would make again
    /// (see [`PromptMachine::start`]). The owner cannot retry it through TS, so the send ends here.
    Unsupported(Cow<'static, str>),
}

#[derive(Debug)]
pub enum PromptOutcome {
    Ready(PromptOutput),
    /// The send stops. `effects` are what TS has stored when it stops: the variable and chat field changes of the
    /// stages that ran (the start trigger, scripts, the memory stage) in order, including `lastMemory` once trimming
    /// records it through the active session. A memory stage that reports an error stores the effects it returns
    /// with the error.
    Failed { reason: PromptFailure, effects: Vec<Effect> },
}

/// How a start trigger waits for its owner.
#[derive(Debug)]
pub struct TriggerWait {
    /// The trigger waits only to let others go on, and nothing is stored.
    pub pauses_loop: bool,
    /// Copies of the message edits the trigger holds. None when the send has others, whose places another message list
    /// would not have.
    pub edits: Option<Vec<Effect>>,
    /// Whether the send wrote the author note, and the lorebook of the chat.
    pub note: bool,
    pub lore: bool,
    /// Copies of the variables the send wrote since its owner last stored them, none while a loop pauses, and of every
    /// field of the character and the persona it wrote.
    pub writes: Vec<Effect>,
}

type Run = Pin<Box<dyn Future<Output = Result<PromptOutcome, StageError>> + Send>>;

enum State {
    Idle(Box<(PromptInput, PromptStages, Option<SelectedModules>)>),
    Running { run: Run, shared: Shared, waiting: bool },
    Finished,
}

/// Whether unsupported inputs can leave preparation to TS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptPolicy {
    /// An unsupported input before a committing host request may fall back to TS.
    FallbackAllowed,
    /// The owner has committed to native execution; unsupported inputs are terminal.
    Owned,
}

/// One send's preparation: `start`, then `resume` with the reply to each host request. Every call should pass the
/// budget of the send; stage calls use the budget of the call that reaches them.
pub struct PromptMachine { state: State, stored: Vec<Effect>, policy: PromptPolicy, paging: Option<Paging>, automatic_window: bool }

struct Paging {
    writer: Box<dyn PreparedWriter>,
    reuse_counts: bool,
    plain_scripts: bool,
}

impl PromptMachine {
    pub fn new(input: PromptInput, stages: PromptStages) -> Self {
        Self::with_policy(input, stages, PromptPolicy::FallbackAllowed)
    }

    /// Selects whether a late unsupported input can fall back or must retain its completed effects.
    pub fn with_policy(input: PromptInput, stages: PromptStages, policy: PromptPolicy) -> Self {
        Self { state: State::Idle(Box::new((input, stages, None))), stored: Vec::new(), policy, paging: None, automatic_window: false }
    }

    /// Installs the canonical capture used by module-capable lore and script stages.
    pub fn with_captured_modules(input: PromptInput, stages: PromptStages, policy: PromptPolicy, modules: SelectedModules) -> Self {
        Self { state: State::Idle(Box::new((input, stages, Some(modules)))), stored: Vec::new(), policy, paging: None, automatic_window: false }
    }

    /// Keep a lazy writer available in case a Start wait adopts a larger conversation. `reuse_counts` says that a count
    /// depends on nothing but its message, `plain_scripts` that no `editprocess` script or plugin hook runs. With both,
    /// old plain messages that the request cannot contain are not read.
    pub fn with_prepared_history(mut self, writer: Box<dyn PreparedWriter>, reuse_counts: bool, plain_scripts: bool) -> Self {
        self.paging = Some(Paging { writer, reuse_counts, plain_scripts });
        self
    }

    /// The window only spares the send older rows. A Start wait that reads the conversation again reads all of it.
    pub fn with_automatic_window(mut self) -> Self {
        self.automatic_window = true;
        self
    }

    /// After `start` or `resume` returned an error, the changes TS has stored when the send throws there, as
    /// [`PromptOutcome::Failed`] carries them; none after an `Unsupported` error the owner can still send through TS.
    /// Later calls return none.
    pub fn take_effects(&mut self) -> Vec<Effect> { std::mem::take(&mut self.stored) }

    /// The changes this send has made before the [`HostRequest::Llm`] it waits for. A later call returns none.
    pub fn take_changes(&mut self) -> Vec<Effect> {
        match &self.state { State::Running { shared, .. } => std::mem::take(&mut lock(shared).changes), _ => Vec::new() }
    }

    /// What the start trigger leaves to its owner around the host request it waits for, or none for a request of another
    /// stage. A later call returns none.
    pub fn take_trigger_wait(&mut self) -> Option<TriggerWait> {
        match &self.state { State::Running { shared, .. } => lock(shared).trigger.take(), _ => None }
    }

    /// Tells the start trigger, before its request is resumed, what happened to the conversation meanwhile. With `stored`
    /// the owner stored every variable the send wrote, which are then no changes of the outcome any more. `changed` are the
    /// chat variables, the global variables and the whole message list as the owner read them again.
    pub fn observe(&mut self, stored: bool, changed: Vec<Effect>) {
        if let State::Running { shared, .. } = &self.state { lock(shared).meanwhile = Some((stored, changed)); }
    }

    /// How many of the changes in the outcome this send had made by the host request it waits for.
    pub fn changes_made(&self) -> usize {
        match &self.state { State::Running { shared, .. } => lock(shared).made, _ => 0 }
    }

    /// Starts the preparation. `Err(StageError::Unsupported(name))`, from `start` or `resume`, leaves the send to TS:
    /// it comes only while every host request so far is one TS can make again without a visible change, a plugin
    /// tokenizer count or a conversation read, and the changes collected by then are dropped, as TS makes them again.
    /// After any other host request (a Lua listener, a plugin hook, a model, embedding or network call) an unsupported
    /// input ends the send as [`PromptFailure::Unsupported`]. [`PromptPolicy::Owned`] always uses that terminal outcome.
    pub fn start(&mut self, budget: &Budget) -> Result<Step<PromptOutcome>, StageError> {
        if !matches!(self.state, State::Idle(_)) { return Err(invalid("start")); }
        let State::Idle(parts) = std::mem::replace(&mut self.state, State::Finished) else { unreachable!() };
        let (input, stages, modules) = *parts;
        let shared = Arc::new(Mutex::new(Exchange::default()));
        let run = prepare(input, stages, shared.clone(), self.policy, modules, self.paging.take(), self.automatic_window);
        self.state = State::Running { run: Box::pin(run), shared, waiting: false };
        self.poll(budget)
    }

    pub fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<PromptOutcome>, StageError> {
        let State::Running { shared, waiting, .. } = &mut self.state else { return Err(invalid("resume")) };
        if !*waiting { return Err(invalid("resume")); }
        lock(shared).reply = Some(reply);
        *waiting = false;
        self.poll(budget)
    }

    fn poll(&mut self, budget: &Budget) -> Result<Step<PromptOutcome>, StageError> {
        let State::Running { run, shared, waiting } = &mut self.state else { return Err(invalid("poll")) };
        lock(shared).budget = Some(budget.clone());
        let polled = run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        let result = match polled {
            Poll::Ready(result) => {
                if result.is_err() { self.stored = std::mem::take(&mut lock(shared).stored); }
                result.map(Step::Done)
            }
            Poll::Pending => match lock(shared).request.take() {
                Some(request) => { *waiting = true; return Ok(Step::NeedsHost(request)); }
                None => Err(invalid("stalled")),
            },
        };
        self.state = State::Finished;
        result
    }
}

pub use crate::notes::SelectedModuleTriggers;

/// Refuses unsupported module contributions and classifies the triggers used by the owner.
pub fn admit_selected_modules(modules: &SelectedModules, budget: &Budget) -> Result<SelectedModuleTriggers, StageError> {
    notes::admit_selected_modules(modules, budget)
}

// The settings the run reads: the stored root under the preset the send uses.
fn settings<'a>(input: &'a PromptInput, budget: &Budget) -> Result<Settings<'a>, StageError> {
    let preset = input.preset.as_ref().filter(|preset| preset.object().is_some()).map(Preset::new).transpose()?;
    Settings::derive(Root::new(&input.root)?, preset, budget)
}

/// The declines the run gives from the stored settings, character, chat and modules before it reads the history,
/// without running it.
pub fn admit_records(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<(), StageError> {
    let db = settings(input, budget)?;
    notes::admit_records(&db, Character::new(&input.character)?, Conversation::new(&input.conversation)?, Some(modules), budget)
        .map(|_| ())
}

/// `promptInfo` as `sendChat` builds it from these records before it prepares the request; `None` while
/// `promptInfoInsideChat` is off.
pub fn prompt_info(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<Option<Value>, StageError> {
    let db = settings(input, budget)?;
    notes::prompt_info(&db, input.preset.as_ref(), Conversation::new(&input.conversation)?, modules, budget)
}

#[cfg(test)]
pub(crate) fn unsupported(name: &'static str) -> StageError { StageError::Unsupported(Cow::Borrowed(name)) }
pub(crate) fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

// Host plumbing: the preparation is an async function polled with a no-op waker. A host request parks it in
// `HostCall` until `resume` stores the reply.

#[derive(Default)]
struct Exchange {
    request: Option<HostRequest>, reply: Option<HostReply>, budget: Option<Budget>, stored: Vec<Effect>,
    /// Copies of the changes made before a pending [`HostRequest::Llm`].
    changes: Vec<Effect>,
    /// The number of changes made before the pending request.
    made: usize,
    trigger: Option<TriggerWait>,
    meanwhile: Option<(bool, Vec<Effect>)>,
}
type Shared = Arc<Mutex<Exchange>>;

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, Exchange> { shared.lock().unwrap_or_else(|error| error.into_inner()) }

struct HostCall { shared: Shared, request: Option<HostRequest> }
impl Future for HostCall {
    type Output = HostReply;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<HostReply> {
        let this = &mut *self;
        let mut exchange = lock(&this.shared);
        if let Some(request) = this.request.take() {
            exchange.request = Some(request);
            return Poll::Pending;
        }
        match exchange.reply.take() { Some(reply) => Poll::Ready(reply), None => Poll::Pending }
    }
}

// Runs a stage call to completion, forwarding each host request it makes.
macro_rules! drive {
    ($ctx:expr, $stage:ident, $first:expr) => {{
        let mut step = $first;
        loop {
            match step {
                Step::Done(value) => break value,
                Step::NeedsHost(request) => {
                    let reply = $ctx.host(request)?.await;
                    let budget = $ctx.budget();
                    step = $ctx.stages.$stage.resume(reply, &budget)?;
                }
            }
        }
    }};
}

/// The stages and the effects collected so far.
pub(crate) struct Ctx {
    shared: Shared,
    pub(crate) stages: PromptStages,
    pub(crate) effects: Vec<Effect>,
    /// A host request TS would make again on a fallback has gone out ([`risunest_ir::stage::HostKind::commits`]: not a
    /// plugin tokenizer count, which TS memoizes only under `db.useTokenizerCaching`, nor a conversation read).
    committed: bool,
    /// The start trigger has begun; until then every change also reaches the trigger stage.
    trigger_started: bool,
    /// The message list as others left it while the start trigger waited.
    messages: Option<Value>,
    pub(crate) history: Option<History>,
    /// The records as others left them meanwhile.
    records: Vec<Effect>,
}

impl Ctx {
    pub(crate) fn budget(&self) -> Budget { lock(&self.shared).budget.clone().expect("a budget before every poll") }

    // Not an `async fn`: the future must not borrow the stages, which are `Send` but not `Sync`. A Lua callback reads the
    // conversation as this send has changed it so far, while the store holds none of these changes until the send ends,
    // so its view gets a copy of every change collected here ahead of those the stage listed. `trigger` hands the trigger
    // stage's completed changes over before it forwards a request, so they are among them.
    pub(crate) fn host(&mut self, mut request: HostRequest) -> Result<impl Future<Output = HostReply> + Send + 'static, StageError> {
        if let HostRequest::Lua { view, .. } = &mut request {
            let budget = self.budget();
            let mut effects = Vec::with_capacity(self.effects.len() + view.effects.len());
            for effect in &self.effects { effects.push(effect.copy(&budget)?); }
            effects.append(&mut view.effects);
            view.effects = effects;
        }
        if matches!(&request, HostRequest::Llm(_) | HostRequest::LlmBatch(_) | HostRequest::LlmStagedBatch(_)) {
            let budget = self.budget();
            let changes = self.effects.iter().map(|effect| effect.copy(&budget)).collect::<Result<Vec<_>, risunest_ir::Error>>()?;
            lock(&self.shared).changes = changes;
        }
        self.committed |= request.kind().commits();
        let mut shared = lock(&self.shared);
        (shared.made, shared.trigger) = (self.effects.len(), None);
        drop(shared);
        Ok(HostCall { shared: self.shared.clone(), request: Some(request) })
    }

    // CBS reads the variables other stages write; its own writes it already holds. The start trigger reads the chat as
    // it stands when it runs (`getVar` through the access's session, `src/ts/process/triggers.ts:1339-1345`,
    // `scriptConversationAccess.ts:93-104`), so every change made before it also goes to the trigger stage, whose CBS
    // and variables are its own.
    pub(crate) fn absorb(&mut self, effects: impl IntoIterator<Item = Effect>, from_text: bool) -> Result<(), StageError> {
        let budget = self.budget();
        for effect in effects {
            if !from_text { self.stages.text.apply(&effect, &budget)?; }
            if !self.trigger_started { self.stages.triggers.apply(&effect, &budget)?; }
            if let Some(history) = &mut self.history {
                match &effect {
                    Effect::Message(edit) => history.apply(edit, &budget)?,
                    Effect::ChatField { field, value } if field.equals_ascii(b"message") => {
                        history.apply(&MessageEdit::Replace { messages: copy(value, &budget)? }, &budget)?;
                    }
                    _ => {}
                }
            }
            self.effects.push(effect);
        }
        Ok(())
    }

    /// `risuChatParser(input, context)`.
    pub(crate) fn parse(&mut self, input: &[u16], context: TextContext) -> Result<js::S, StageError> {
        let budget = self.budget();
        let output = self.stages.text.process(&js::text(input, &budget)?, &context, &budget)?;
        let text = js::units(&output.text, &budget)?;
        self.absorb(output.effects, true)?;
        Ok(text)
    }

    pub(crate) fn parse_plain(&mut self, input: &[u16]) -> Result<js::S, StageError> { self.parse(input, TextContext::default()) }

    /// `tokenizer.tokenizeChat(message)`.
    pub(crate) async fn count(&mut self, message: &PromptMessage) -> Result<f64, StageError> {
        let budget = self.budget();
        let first = self.stages.tokens.count(TokenInput::Message(message), &budget)?;
        Ok(f64::from(drive!(self, tokens, first)))
    }

    /// `tokenize(text)`.
    pub(crate) async fn count_text(&mut self, text: &Text) -> Result<f64, StageError> {
        let budget = self.budget();
        let first = self.stages.tokens.count(TokenInput::Text(text), &budget)?;
        Ok(f64::from(drive!(self, tokens, first)))
    }

    /// `processScriptFull(...).data`.
    pub(crate) async fn script(&mut self, request: ScriptRequest, history: Option<history::ScriptHistory<'_>>) -> Result<js::S, StageError> {
        let budget = self.budget();
        let mut step = self.stages.scripts.run(request, &budget);
        let output = loop {
            let reply = match step {
                Ok(Step::Done(output)) => break output,
                Ok(Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index }))) => {
                    history.ok_or_else(|| invalid("repeat-back-greeting"))
                        .and_then(|history| history.repeat_back(chat_index, &self.effects, &self.budget()))
                }
                Ok(Step::NeedsHost(request)) => match self.host(request) {
                    Ok(call) => Ok(call.await),
                    Err(error) => Err(error),
                },
                Err(error) => {
                    self.effects.extend(self.stages.scripts.take_failure_effects());
                    return Err(error);
                }
            };
            let budget = self.budget();
            step = reply.and_then(|reply| self.stages.scripts.resume(reply, &budget));
        };
        // The runner has already applied its injections to the shared CBS processor.
        self.absorb(output.effects, true)?;
        js::units(&output.text, &self.budget())
    }

    pub(crate) async fn lore(&mut self) -> Result<LoreOutput, StageError> {
        let budget = self.budget();
        for effect in &self.effects { self.stages.lore.apply_preparation_effect(effect, &budget)?; }
        if let Some(history) = &self.history {
            let view = Effect::ObservedHistory { source: history.as_source(&budget)? };
            self.stages.lore.apply_preparation_effect(&view, &budget)?;
        }
        let mut step = self.stages.lore.select(&budget);
        loop {
            match step {
                Ok(Step::Done(mut output)) => {
                    let effects = std::mem::take(&mut output.effects);
                    self.absorb(effects, false)?;
                    return Ok(output);
                }
                Ok(Step::NeedsHost(request)) => {
                    step = match self.host(request) {
                        Ok(call) => {
                            let reply = call.await;
                            let budget = self.budget();
                            self.stages.lore.resume(reply, &budget)
                        }
                        Err(error) => Err(error),
                    };
                }
                Err(error) => {
                    self.effects.extend(self.stages.lore.take_effects());
                    return Err(error);
                }
            }
        }
    }

    // `drive!` with `TriggerRunner::take_effects`: the completed prefix leaves the run before each host request, and
    // a failed run still hands over the writes TS stores after a failure.
    pub(crate) async fn trigger(&mut self, request: TriggerRequest) -> Result<TriggerOutput, StageError> {
        let budget = self.budget();
        self.trigger_started = true;
        let first = self.stages.triggers.run(request, &budget);
        let mut step = self.trigger_step(first)?;
        loop {
            match step {
                Step::Done(mut output) => {
                    let effects = std::mem::take(&mut output.effects);
                    self.absorb(effects, false)?;
                    return Ok(output);
                }
                Step::NeedsHost(request) => {
                    let effects = self.stages.triggers.take_effects();
                    self.absorb(effects, false)?;
                    let wait = self.trigger_wait()?;
                    let call = self.host(request)?;
                    lock(&self.shared).trigger = Some(wait);
                    let reply = call.await;
                    self.observe(true)?;
                    let budget = self.budget();
                    let next = self.stages.triggers.resume(reply, &budget);
                    step = self.trigger_step(next)?;
                }
            }
        }
    }

    fn trigger_wait(&self) -> Result<TriggerWait, StageError> {
        let budget = self.budget();
        let pauses_loop = self.stages.triggers.pauses_loop();
        let held = self.stages.triggers.held();
        let edits = if self.effects.iter().any(changes_messages) { None } else {
            Some(held.iter().filter(|effect| changes_messages(effect)).map(|effect| effect.copy(&budget)).collect::<Result<_, _>>()?)
        };
        let wrote = |name: &[u8]| self.effects.iter().chain(held.iter().copied())
            .any(|effect| matches!(effect, Effect::ChatField { field, .. } if field.equals_ascii(name)));
        let writes = self.effects.iter().filter(|effect| match effect {
            Effect::ChatVariable { .. } => !pauses_loop,
            Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. } => true,
            _ => false,
        });
        let writes = writes.map(|effect| effect.copy(&budget)).collect::<Result<_, _>>()?;
        Ok(TriggerWait { pauses_loop, edits, note: wrote(b"note"), lore: wrote(b"localLore"), writes })
    }

    // `trigger` is set while the start trigger still reads on.
    fn observe(&mut self, trigger: bool) -> Result<(), StageError> {
        let Some((stored, changed)) = lock(&self.shared).meanwhile.take() else { return Ok(()) };
        let budget = self.budget();
        if stored { self.effects.retain(|effect| !matches!(effect, Effect::ChatVariable { .. })); }
        for effect in changed {
            // The trigger reads its own value until that is stored over this one.
            let own = |own: &Effect| matches!((own, &effect), (Effect::ChatVariable { name: own, .. }, Effect::ChatVariable { name, .. }) if own.equals(name));
            if self.effects.iter().any(own) { continue; }
            if trigger { self.stages.triggers.observe(&effect, &budget)?; }
            match effect {
                // The trigger still holds its own edits.
                Effect::Message(ref edit) if !matches!(edit, MessageEdit::Replace { .. }) => continue,
                _ => self.stages.text.apply(&effect, &budget)?,
            }
            match effect {
                Effect::ObservedHistory { source } => {
                    self.history = Some(History::new(source));
                    self.messages = None;
                }
                Effect::Message(MessageEdit::Replace { messages }) => match &mut self.history {
                    Some(history) => *history = History::new(risunest_records::history::stored(messages, history.floor())),
                    None => self.messages = Some(messages),
                },
                Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. } => {
                    // TypeScript stores a record at once, so this value is the later one.
                    self.effects.retain(|own| !same_name(own, &effect));
                    self.records.push(effect);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn trigger_step(&mut self, step: Result<Step<TriggerOutput>, StageError>) -> Result<Step<TriggerOutput>, StageError> {
        if step.is_err() {
            let effects = self.stages.triggers.take_effects();
            self.effects.extend(effects);
        }
        step
    }

    pub(crate) async fn memory(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Value)>, history_start_index: usize)
        -> Result<MemoryOutput, StageError> {
        let budget = self.budget();
        let first = self.stages.memory.run_with_history(input, raw_memos, history_start_index, &budget)?;
        self.finish_memory(first).await
    }

    async fn finish_memory(&mut self, first: Step<MemoryOutput>) -> Result<MemoryOutput, StageError> {
        let mut output: MemoryOutput = drive!(self, memory, first);
        let effects = std::mem::take(&mut output.effects);
        self.absorb(effects, false)?;
        Ok(output)
    }

    pub(crate) fn record(&mut self, effect: Effect) -> Result<(), StageError> { self.absorb(vec![effect], false) }
}

/// The messages `sendChatInternal` holds, by object identity: TS pushes one object into several places and mutates it
/// in place (system merging, `systemizeChat`, cache points, the final trim, the token recheck), so the groups and the
/// final array hold indices into `arena`.
#[derive(Debug, Default)]
pub(crate) struct Prompt {
    pub(crate) arena: Vec<PromptMessage>,
    pub(crate) groups: Groups,
    /// The entries lorebook activations made, wherever they were placed.
    pub(crate) lore: HashSet<usize>,
    /// What each entry of the final array was built from.
    pub(crate) parts: Parts,
}

impl Prompt {
    pub(crate) fn add(&mut self, message: PromptMessage) -> usize { self.arena.push(message); self.arena.len() - 1 }
    pub(crate) fn add_lore(&mut self, message: PromptMessage) -> usize {
        let index = self.add(message);
        self.lore.insert(index);
        index
    }
}

/// `unformated`, in its key order.
#[derive(Debug, Default)]
pub(crate) struct Groups {
    pub(crate) main: Vec<usize>,
    pub(crate) jailbreak: Vec<usize>,
    pub(crate) chats: Vec<usize>,
    pub(crate) lorebook: Vec<usize>,
    pub(crate) global_note: Vec<usize>,
    pub(crate) author_note: Vec<usize>,
    pub(crate) last_chat: Vec<usize>,
    pub(crate) description: Vec<usize>,
    pub(crate) post_everything: Vec<usize>,
    pub(crate) persona_prompt: Vec<usize>,
}

impl Groups {
    pub(crate) fn in_order(&self) -> [&Vec<usize>; 10] {
        [&self.main, &self.jailbreak, &self.chats, &self.lorebook, &self.global_note, &self.author_note, &self.last_chat,
            &self.description, &self.post_everything, &self.persona_prompt]
    }
    /// `unformated[key]` and `formatOrderTokenSources[key]`; `None` for a key `unformated` lacks.
    pub(crate) fn by_key(&self, key: &[u16]) -> Option<(&Vec<usize>, PromptSource)> {
        const KEYS: [(&str, PromptSource); 10] = [("main", PromptSource::Prompt), ("jailbreak", PromptSource::Prompt),
            ("chats", PromptSource::Chat), ("lorebook", PromptSource::Lorebook), ("globalNote", PromptSource::Prompt),
            ("authorNote", PromptSource::AuthorNote), ("lastChat", PromptSource::Chat), ("description", PromptSource::Description),
            ("postEverything", PromptSource::PostEverything), ("personaPrompt", PromptSource::Persona)];
        let index = KEYS.iter().position(|(name, _)| js::equals(key, name))?;
        Some((self.in_order()[index], KEYS[index].1))
    }
}

/// `{ role, content }`.
pub(crate) fn message(role: Role, content: &[u16], budget: &Budget) -> Result<PromptMessage, StageError> {
    Ok(PromptMessage::new(role, js::text(content, budget)?))
}

fn copy_texts(values: &Option<Vec<Text>>, budget: &Budget) -> Result<Option<Vec<Text>>, StageError> {
    let Some(values) = values else { return Ok(None) };
    let mut output = Vec::with_capacity(values.len());
    for value in values { output.push(value.copy(budget)?); }
    Ok(Some(output))
}

fn copy_text(value: &Option<Text>, budget: &Budget) -> Result<Option<Text>, StageError> {
    Ok(value.as_ref().map(|value| value.copy(budget)).transpose()?)
}

fn copy_extra(extra: &[(Text, Value)], budget: &Budget) -> Result<Vec<(Text, Value)>, StageError> {
    extra.iter().map(|(key, value)| Ok((key.copy(budget)?, copy(value, budget)?))).collect()
}

/// `safeStructuredClone(message)`.
pub(crate) fn clone_message(message: &PromptMessage, budget: &Budget) -> Result<PromptMessage, StageError> {
    let multimodals = match &message.multimodals {
        None => None,
        Some(values) => {
            let mut output = Vec::with_capacity(values.len());
            for value in values {
                let MultimodalData::Inline(text) = &value.data;
                let data = MultimodalData::Inline(text.copy(budget)?);
                output.push(Multimodal { kind: value.kind, data, width: value.width, height: value.height, extra: copy_extra(&value.extra, budget)? });
            }
            Some(output)
        }
    };
    Ok(PromptMessage {
        role: message.role,
        content: message.content.copy(budget)?,
        memo: copy_text(&message.memo, budget)?,
        name: copy_text(&message.name, budget)?,
        removable: message.removable,
        attr: copy_texts(&message.attr, budget)?,
        multimodals,
        thoughts: copy_texts(&message.thoughts, budget)?,
        cache_point: message.cache_point,
        extra: copy_extra(&message.extra, budget)?,
    })
}

/// `chat.content.trim() !== '' || chat.multimodals?.length > 0`.
pub(crate) fn sendable(message: &PromptMessage) -> bool {
    message.content.units().any(|unit| !js::is_space(unit)) || message.multimodals.as_ref().is_some_and(|values| !values.is_empty())
}

pub(crate) fn role_name(role: Role) -> &'static str { role.name() }

/// The checks `sendChatInternal` makes on `aiModel`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Model {
    /// `aiModel.startsWith('gpt')`.
    pub(crate) gpt: bool,
    /// `pushPrompts` merges consecutive system messages for these models.
    pub(crate) merges_system: bool,
    pub(crate) novelai: bool,
}

impl Model {
    pub(crate) fn read(settings: &Settings<'_>, budget: &Budget) -> Result<Self, StageError> {
        let model = settings.text("aiModel", budget)?.as_ref().map_or_else(
            || Ok(js::s("gemini-3-flash-preview")), |model| js::units(model, budget))?;
        let gpt = model.starts_with(&js::s("gpt"));
        let merges_system = gpt || model.starts_with(&js::s("claude")) || js::equals(&model, "openrouter") || js::equals(&model, "reverse_proxy");
        Ok(Self { gpt, merges_system, novelai: model.starts_with(&js::s("novelai")) })
    }
}

async fn prepare(mut input: PromptInput, stages: PromptStages, shared: Shared, policy: PromptPolicy, modules: Option<SelectedModules>,
    paging: Option<Paging>, automatic_window: bool) -> Result<PromptOutcome, StageError> {
    let history = input.history.take().map(History::new);
    let mut ctx = Ctx { shared, stages, effects: Vec::new(), committed: false, trigger_started: false, messages: None, history, records: Vec::new() };
    match run(&mut ctx, &input, modules.as_ref(), paging, automatic_window).await {
        // TS sends from the start and makes every change again, so the collected ones are dropped.
        Err(StageError::Unsupported(name)) if !ctx.committed && policy == PromptPolicy::FallbackAllowed => Err(StageError::Unsupported(name)),
        // TS would repeat a host call that has run.
        Err(StageError::Unsupported(name)) => Ok(failed(&mut ctx, PromptFailure::Unsupported(name))),
        // TS throws with these stored; the owner takes them through `PromptMachine::take_effects`.
        Err(error) => {
            let effects = stored(&mut ctx);
            lock(&ctx.shared).stored = effects;
            Err(error)
        }
        outcome => outcome,
    }
}

// The outcome of a send that stops before its request, with what TS has stored by then.
fn failed(ctx: &mut Ctx, reason: PromptFailure) -> PromptOutcome { PromptOutcome::Failed { reason, effects: stored(ctx) } }

fn stored(ctx: &mut Ctx) -> Vec<Effect> {
    std::mem::take(&mut ctx.effects)
}

fn changes_messages(effect: &Effect) -> bool {
    matches!(effect, Effect::Message(_)) || matches!(effect, Effect::ChatField { field, .. } if field.equals_ascii(b"message"))
}

/// The `message` array others left while the start trigger waited, or else the stored one, with every message change the
/// stages before the history made, in order, as `{ message }`; `None` when nobody changed it.
fn adopted_messages(ctx: &Ctx, conversation: Conversation<'_>, history_start: usize, budget: &Budget) -> Result<Option<Value>, StageError> {
    let changes = |effect: &&Effect| changes_messages(effect);
    let messages = match &ctx.messages {
        Some(messages) => messages,
        None => conversation.get("message", budget)?.unwrap_or(&Value::Undefined),
    };
    let applied = |effect: &&Effect| match effect {
        Effect::Message(edit) => risunest_records::edits::message_edit_applies(messages, history_start, edit),
        _ => changes(effect),
    };
    if ctx.messages.is_none() && !ctx.effects.iter().any(|effect| applied(&effect)) { return Ok(None); }
    let mut adopted = Value::Object(OwnedVec::new(budget)?);
    adopted.define(Text::from_str("message", budget)?, copy(messages, budget)?, budget)?;
    for effect in ctx.effects.iter().filter(changes) {
        risunest_records::edits::apply_window_conversation_effect(&mut adopted, history_start, effect, budget)?;
    }
    Ok(Some(adopted))
}

/// Whether the stages before the history removed every message of the window.
fn loaded_messages_removed(ctx: &Ctx, conversation: Conversation<'_>, history_start: usize) -> Result<bool, StageError> {
    if let Some(history) = &ctx.history { return Ok(history.is_empty()); }
    let budget = ctx.budget();
    let Some(adopted) = adopted_messages(ctx, conversation, history_start, &budget)? else { return Ok(false) };
    let removed = Conversation::new(&adopted)?.messages(&budget)?.is_empty();
    Ok(removed)
}

/// The stored character with what others wrote while the start trigger waited and every character write the stages before
/// the history made, in order; `None` without any.
fn written_character(ctx: &Ctx, character: &Value, budget: &Budget) -> Result<Option<Value>, StageError> {
    let mut written = None;
    for effect in ctx.records.iter().chain(&ctx.effects) {
        if !matches!(effect, Effect::CharacterField { .. } | Effect::CharacterValue { .. }) { continue; }
        let target = match &mut written { Some(target) => target, None => written.insert(copy(character, budget)?) };
        apply_character_effect(target, effect, budget)?;
    }
    Ok(written)
}

/// Applies a character write to the record read by later stages, leaving its other fields (including filtered triggers) intact.
pub fn apply_character_effect(character: &mut Value, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
    let (field, value) = match effect {
        Effect::CharacterValue { field, value } => (field, copy(value, budget)?),
        Effect::CharacterField { field, value } => (field, Value::Text(value.copy(budget)?)),
        _ => return Ok(()),
    };
    character.define(field.copy(budget)?, value, budget)?;
    Ok(())
}

/// `runTrigger(currentChar, 'start', { chat })`.
fn start_trigger() -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Start, display: None, manual_name: None, display_mode: false, temp_vars: None,
        trigger_id: None, cbs_variables: risunest_ir::stage::TriggerCbsVariables::TriggerScope }
}

async fn run(ctx: &mut Ctx, input: &PromptInput, modules: Option<&SelectedModules>, mut paging: Option<Paging>, automatic_window: bool)
    -> Result<PromptOutcome, StageError> {
    let budget = ctx.budget();
    let db = settings(input, &budget)?;
    let character = Character::new(&input.character)?;
    let conversation = Conversation::new(&input.conversation)?;
    let rows = if ctx.history.is_some() { Vec::new() } else { conversation.messages(&budget)? };
    let stored_history = ctx.history.as_ref().map(|history| history.as_source(&budget)).transpose()?;
    let selection = match &ctx.history {
        Some(source) => history::select_history(source, &budget)?,
        None => history::select(&rows, &budget)?,
    };
    // Every decline up to the description comes before the first host request; one found after a host request TS
    // would make again ends the send (see `prepare`).
    let module_lua = notes::admit_records(&db, character, conversation, modules, &budget)?;
    // The start trigger runs after the greeting's editprocess hooks and Lua listeners, so the declines its records
    // decide come here.
    ctx.stages.triggers.admit(&start_trigger(), &budget)?;
    let model = Model::read(&db, &budget)?;
    let max_context = db.number("maxContext", &budget)?.filter(|value| value.is_finite()).unwrap_or(4000.0);
    let max_response = db.number("maxResponse", &budget)?.filter(|value| value.is_finite()).unwrap_or(500.0);
    let empty = Value::Object(OwnedVec::new(&budget)?);
    let prompt_settings = db.object("promptSettings", &budget)?.unwrap_or(Fields::new(&empty, "promptSettings")?);
    let max_thought_depth = history::max_thought_depth(prompt_settings, &budget)?;
    // A saved summary skips stored messages, but only an explicit limit skips the greeting and numbers rows for scripts
    // by their stored position.
    let covered = ctx.stages.memory.summary_boundary();
    let explicit_window = input.history_start.is_some() && covered.is_none();
    let history_offset = input.history_start.unwrap_or_default();
    let greeting_outside_window = explicit_window && history_offset > 0 && !input.history_ended_at_all_before;
    let greeting = if selection.reset_by_all_before || greeting_outside_window { None }
        else { Some(history::greeting_source(character, conversation, &budget)?) };
    history::parse_current_chat(ctx, &rows, input.history_start)?;

    let mut prompt = Prompt::default();
    let template = items::Template::read(&db, character, prompt_settings, &budget)?;
    if template.cards.is_none() { notes::main_prompts(ctx, &mut prompt, &db, character)?; }
    notes::author_note(ctx, &mut prompt, &db, conversation)?;
    if db.truthy("chainOfThought", &budget)? && !(template.using && prompt_settings.truthy("customChainOfThought", &budget)?) {
        let instruction = js::s("<instruction> - before respond everything, Think step by step as a ai assistant how would you respond inside <Thoughts> xml tag. this must be less than 5 paragraphs.</instruction>");
        let index = prompt.add(message(Role::System, &instruction, &budget)?);
        prompt.groups.post_everything.push(index);
    }
    let description = notes::description(ctx, &mut prompt, &db, character, conversation, input.history_start).await?;
    let lore = Placement::new(ctx.lore().await?.fragments);
    lore.groups(ctx, &mut prompt)?;
    notes::persona(ctx, &mut prompt, &db, conversation)?;
    notes::inlay_instructions(&mut prompt, character, &budget)?;
    lore.depth_zero(ctx, &mut prompt)?;

    let mut tokens = max_response + 50.0;
    let mut state = items::CardState::default();
    tokens += items::count_items(ctx, &prompt, &lore, &template, description, &db, character, prompt_settings, &mut state).await?;
    let budget = ctx.budget();
    let mut chats: Vec<usize> = Vec::new();
    let mut counts = OwnedVec::new(&budget)?;
    let reuse_counts = paging.as_ref().is_some_and(|page| page.reuse_counts);
    for example in examples::read(character, &budget)? {
        let content = ctx.parse_plain(&example.content)?;
        let mut entry = message(example.role, &content, &budget)?;
        entry.name = example.name.map(|name| Text::from_str(name, &budget)).transpose()?;
        entry.memo = example.memo.map(|memo| Text::from_str(memo, &budget)).transpose()?;
        chats.push(prompt.add(entry));
    }
    for &index in &chats {
        let count = ctx.count(&prompt.arena[index]).await?;
        tokens += count;
        if reuse_counts { counts.push(Some(count as u32))?; }
    }
    let budget = ctx.budget();
    if !model.novelai && !prompt_settings.truthy("trimStartNewChat", &budget)? {
        let mut start = message(Role::System, &js::s("[Start a new chat]"), &budget)?;
        start.memo = Some(Text::from_str("NewChat", &budget)?);
        chats.push(prompt.add(start));
        if reuse_counts { counts.push(None)?; }
    }
    if let Some(greeting) = greeting {
        let greeting = history::greeting(ctx, &greeting, character, &template, prompt_settings).await?;
        let count = ctx.count(&greeting).await?;
        tokens += count;
        if reuse_counts { counts.push(Some(count as u32))?; }
        chats.push(prompt.add(greeting));
    }
    let trigger = ctx.trigger(start_trigger()).await?;
    tokens += f64::from(trigger.tokens);
    if trigger.stop_sending { return Ok(failed(ctx, PromptFailure::StopSending)); }
    // An explicit window still leaves messages out once a wait of the trigger read the chat again, also when it starts at
    // the end of a shorter one.
    let windowed = input.history_start.is_some() && !(automatic_window && ctx.history.is_some());
    if greeting_outside_window && (!windowed || loaded_messages_removed(ctx, conversation, history_offset)?) {
        // Nothing stands in for the greeting any more. Its own scripts can write the character and the messages, so both
        // are read again below.
        let budget = ctx.budget();
        let written = written_character(ctx, &input.character, &budget)?;
        let character = match &written { Some(written) => Character::new(written)?, None => character };
        let source = history::greeting_source(character, conversation, &budget)?;
        let greeting = history::greeting(ctx, &source, character, &template, prompt_settings).await?;
        let count = ctx.count(&greeting).await?;
        tokens += count;
        if reuse_counts { counts.push(Some(count as u32))?; }
        chats.push(prompt.add(greeting));
    }
    // `currentChar` is the stored character, which the trigger's and its Lua's writes changed in place.
    let budget = ctx.budget();
    let written = written_character(ctx, &input.character, &budget)?;
    let character = match &written { Some(written) => Character::new(written)?, None => character };
    // TS adopts the trigger's chat (`currentChat = triggerResult.chat`, `index.svelte.ts:1861-1882`) and selects the
    // history again over it (`beginPromptHistoryOperation` and `selectPromptHistory`, `:1910-1921`).
    let budget = ctx.budget();
    let source = ctx.history.take();
    let history_offset = source.as_ref().map_or(history_offset, History::floor);
    let adopted = if source.is_some() { None } else { adopted_messages(ctx, conversation, history_offset, &budget)? };
    let (rows, selection) = match (&source, &adopted) {
        (Some(source), _) => (Vec::new(), history::select_history(source, &budget)?),
        (_, Some(adopted)) => {
            let rows = Conversation::new(adopted)?.messages(&budget)?;
            let selection = history::select(&rows, &budget)?;
            (rows, selection)
        }
        _ => (rows, selection),
    };
    let mut adopted_memos = OwnedVec::new(&budget)?;
    let mut selected_memos = OwnedVec::new(&budget)?;
    let mut raw_memos = OwnedVec::new(&budget)?;
    let history_start_index = chats.len();
    if source.is_none() || windowed { paging = None; }
    let memory = notes::uses_memory(&db, character, &budget)?;
    let mut keep_from = 0;
    let mut counted_rows = OwnedVec::new(&budget)?;
    let skips_plain = paging.as_ref().is_some_and(|page| page.reuse_counts && page.plain_scripts)
        && !(template.using && prompt_settings.truthy("sendName", &budget)?);
    if let Some(source) = source.as_ref().filter(|_| skips_plain) {
        if memory {
            let current = source.as_source(&budget)?;
            let unchanged = stored_history.as_ref().is_some_and(|stored| Arc::ptr_eq(stored, &current));
            if unchanged && !selection.reset_by_all_before {
                keep_from = ctx.stages.memory.select_paged_boundary(&budget)?.unwrap_or_default();
            }
        } else {
            // The marker has no first charge, but trimming deducts it.
            let mut rest = tokens;
            for (&index, count) in chats.iter().zip(counts.as_slice()) {
                rest -= match count { Some(count) => f64::from(*count), None => ctx.count(&prompt.arena[index]).await? };
            }
            let first = history_offset + selection.start;
            if let Some(start) = accounting::trimmed_prefix(ctx, source, first, rest, max_context, &mut counted_rows).await? {
                (keep_from, tokens) = (start, rest);
                prompt.arena.truncate(prompt.arena.len() - chats.len());
                chats.clear();
            }
        }
    }
    drop(stored_history);
    let budget = ctx.budget();
    let history = history::ScriptHistory { source: source.as_ref(), conversation, character, adopted: adopted.as_ref(),
        offset: history_offset, ordinal_start: (!explicit_window || !windowed).then(|| covered.unwrap_or_default()),
        effects_start: ctx.effects.len(), keep_from };
    if let Some(page) = &mut paging {
        // Examples, marker and greeting are still the trailing entries. Move them into prompt order
        // before the first history count. The marker has no first charge.
        let start = prompt.arena.len() - chats.len();
        for (position, entry) in prompt.arena.drain(start..).enumerate() {
            debug_assert_eq!(chats[position], start + position);
            let count = counts.as_slice().get(position).copied().flatten();
            page.writer.append(entry, None, count, &budget)?;
        }
        chats.clear();
    }
    tokens += history::messages(ctx, &mut prompt, &mut chats, &mut raw_memos, &rows, &selection, history, &db, &template,
        prompt_settings, max_thought_depth, &input.assets, modules.map(SelectedModules::records).unwrap_or_default(),
        paging.as_mut().map(|page| page.writer.as_mut() as &mut dyn PreparedWriter), reuse_counts, &mut adopted_memos, &mut counted_rows).await?;
    for (index, raw) in adopted_memos.as_slice() { raw_memos.push((*index, raw))?; }
    drop(source);
    tokens += lore.count_depth(ctx).await?;

    let budget = ctx.budget();
    let edits_request = module_lua || character.has_lua_trigger(&budget)?;
    let mut retained = OwnedVec::<Charge>::new(&budget)?;
    let prepared = paging.map(|page| page.writer.finish(&budget)).transpose()?;
    if let Some(prepared) = &prepared {
        if memory {
            let first = ctx.stages.memory.run_paged(prepared.clone(), tokens, max_context, history_start_index, &budget)?;
            let output = ctx.finish_memory(first).await?;
            if let Some(error) = output.error { return Ok(failed(ctx, PromptFailure::Memory(error))); }
            let budget = ctx.budget();
            let _list = budget.reserve_owned(output.chats.capacity().saturating_mul(std::mem::size_of::<PromptMessage>()))?;
            retain_rows(&mut retained, &mut prompt, &mut chats, output.chats.len(), &budget)?;
            for row in &output.chats { retained.push(budget.reserve_owned(row.retained_vec_bytes())?)?; }
            if edits_request {
                keep_prepared_memos(prepared.as_ref(), &output.chats, prompt.arena.len(), &mut selected_memos, &budget)?;
            }
            for row in output.chats { chats.push(prompt.add(row)); }
        } else {
            let start = match accounting::trim_prepared(ctx, prepared.as_ref(), tokens, max_context).await? {
                Ok(start) => start,
                Err(required_tokens) => return Ok(failed(ctx, PromptFailure::ContextLimit { required_tokens, recheck: false })),
            };
            let budget = ctx.budget();
            retain_rows(&mut retained, &mut prompt, &mut chats, prepared.len() - start, &budget)?;
            for at in start..prepared.len() {
                let row = prepared.row(at, &budget)?;
                retained.push(budget.reserve_owned(row.retained_vec_bytes())?)?;
                let index = prompt.add(row);
                if let Some(raw) = prepared.meta(at, &budget)?.raw_memo { selected_memos.push((index, raw))?; }
                chats.push(index);
            }
        }
        for (index, raw) in selected_memos.as_slice() { raw_memos.push((*index, raw))?; }
    } else if memory {
        let mut input_chats = Vec::with_capacity(chats.len());
        let mut input_memos = OwnedVec::new(&budget)?;
        for (position, &index) in chats.iter().enumerate() {
            input_chats.push(clone_message(&prompt.arena[index], &budget)?);
            if let Ok(at) = raw_memos.as_slice().binary_search_by_key(&index, |(index, _)| *index) {
                input_memos.push((position, copy(raw_memos.as_slice()[at].1, &budget)?))?;
            }
        }
        let memory_input = MemoryInput { chats: input_chats, current_tokens: tokens, max_context_tokens: max_context };
        let output = ctx.memory(memory_input, input_memos, history_start_index).await?;
        if let Some(error) = output.error {
            return Ok(failed(ctx, PromptFailure::Memory(error)));
        }
        if edits_request { keep_memory_memos(&prompt, &chats, &output.chats, &mut raw_memos, &budget)?; }
        chats = output.chats.into_iter().map(|entry| prompt.add(entry)).collect();
    } else {
        if let Err(required_tokens) = accounting::trim(ctx, &prompt, &mut chats, tokens, max_context).await? {
            return Ok(failed(ctx, PromptFailure::ContextLimit { required_tokens, recheck: false }));
        }
    }
    drop(prepared);
    if !memory {
        // `chats[0].memo` with no chat left throws.
        let first = chats.first().ok_or_else(|| invalid("chats"))?;
        let budget = ctx.budget();
        budget.work(raw_memos.as_slice().len())?;
        let memo = if let Some((_, raw)) = raw_memos.as_slice().iter().find(|(index, _)| index == first) {
            copy(raw, &budget)?
        } else {
            match &prompt.arena[*first].memo { Some(memo) => Value::Text(memo.copy(&budget)?), None => Value::Undefined }
        };
        ctx.record(Effect::ChatField { field: Text::from_str("lastMemory", &budget)?, value: memo })?;
    }
    let biases = notes::biases(ctx, &db, character)?;

    let budget = ctx.budget();
    let mut memories = Vec::new();
    if template.cards.is_none() {
        let last = chats.pop().ok_or_else(|| invalid("chats"))?;
        prompt.groups.last_chat.push(last);
    }
    for index in chats {
        let memo = prompt.arena[index].memo.as_ref();
        let memory = memo.is_some_and(|memo| memo.equals_ascii(b"supaMemory") || memo.equals_ascii(b"hypaMemory"));
        if !memory {
            prompt.arena[index].removable = Some(true);
        } else if state.memory_card_used {
            // The memory card places it; its slot in the chats is an empty system message, which the filter drops.
            memories.push(index);
            continue;
        } else {
            let content = js::units(&prompt.arena[index].content, &budget)?;
            let wrapped = js::concat(&[&js::s("<Previous Conversation>"), &content, &js::s("</Previous Conversation>")]);
            prompt.arena[index].content = js::text(&wrapped, &budget)?;
        }
        if sendable(&prompt.arena[index]) { prompt.groups.chats.push(index); }
    }
    lore.insert_depth(ctx, &mut prompt)?;
    if trigger.system_prompt_end.len_units() != 0 {
        let index = prompt.add(PromptMessage::new(Role::System, trigger.system_prompt_end.copy(&budget)?));
        prompt.groups.post_everything.push(index);
    }
    if trigger.system_prompt_history_end.len_units() != 0 {
        let index = prompt.add(PromptMessage::new(Role::System, trigger.system_prompt_history_end.copy(&budget)?));
        prompt.groups.last_chat.push(index);
    }
    if trigger.system_prompt_start.len_units() != 0 {
        let index = prompt.add(PromptMessage::new(Role::System, trigger.system_prompt_start.copy(&budget)?));
        prompt.groups.last_chat.insert(0, index);
    }

    if input.continue_instruction {
        let index = prompt.add(PromptMessage::new(Role::System, Text::from_str("[Continue the last response]", &budget)?));
        prompt.groups.post_everything.push(index);
    }
    let mut prompt_text = if db.truthy("promptInfoInsideChat", &budget)? && db.truthy("promptTextInfoInsideChat", &budget)? {
        Some(OwnedVec::new(&budget)?)
    } else { None };
    let mut formated = items::assemble(ctx, &mut prompt, &lore, &template, description, &memories, &db, character, prompt_settings,
        model, &state, prompt_text.as_mut()).await?;
    let mut prompt_text = prompt_text.map(Value::Array);
    let budget = ctx.budget();
    for &index in &formated { prompt.arena[index].content = prompt.arena[index].content.trim(&budget)?; }
    notes::depth_prompt(ctx, &mut prompt, &mut formated, character)?;
    let mut sources: Vec<Option<usize>> = formated.iter().copied().map(Some).collect();
    if edits_request {
        if let Some(edited) = edit_request(ctx, &mut prompt, &formated, raw_memos.as_slice(), model.merges_system).await? {
            sources = breakdown::match_after_edit(&prompt, &formated, &edited, &ctx.budget())?;
            formated = edited;
        }
        if let Some(original) = &prompt_text {
            // The metadata pass sees the wire listener's writes, even when there are no template rows.
            let payload = copy(original, &ctx.budget())?;
            let edited = run_edit_request(ctx, payload).await?;
            if !matches!(edited, Value::Undefined | Value::Null) { prompt_text = Some(edited); }
        }
    }
    let (input_tokens, counts) = match accounting::recheck(ctx, &mut prompt, &mut formated, max_context).await? {
        Ok(counted) => counted,
        Err(required_tokens) => return Ok(failed(ctx, PromptFailure::ContextLimit { required_tokens, recheck: true })),
    };
    let output_tokens = if input_tokens + max_response > max_context { max_context - input_tokens } else { max_response };
    let token_breakdown = breakdown::breakdown(ctx, &prompt, &sources, &counts).await?;
    let budget = ctx.budget();
    let messages = formated.iter().map(|index| clone_message(&prompt.arena[*index], &budget)).collect::<Result<_, _>>()?;
    Ok(PromptOutcome::Ready(PromptOutput { messages, prompt_text, input_tokens, output_tokens, max_tokens: max_response, max_context, token_breakdown,
        biases, effects: std::mem::take(&mut ctx.effects) }))
}

fn memo_origin_key(message: &PromptMessage) -> Option<(&str, Role, &str)> {
    let memo = message.memo.as_ref()?.as_unicode()?;
    Some((memo, message.role, message.content.as_unicode()?))
}

fn retain_rows(charges: &mut OwnedVec<Charge>, prompt: &mut Prompt, chats: &mut Vec<usize>, count: usize, b: &Budget)
    -> Result<(), StageError> {
    let bytes = std::mem::size_of::<PromptMessage>() + std::mem::size_of::<usize>();
    charges.push(b.reserve_owned(count.saturating_mul(bytes))?)?;
    prompt.arena.try_reserve_exact(count).map_err(|_| StageError::Limit("allocation".into()))?;
    chats.try_reserve_exact(count).map_err(|_| StageError::Limit("allocation".into()))?;
    Ok(())
}

// Retain only output keys. An identical input with a text ID can also make a numeric origin ambiguous.
fn keep_prepared_memos(before: &dyn PreparedHistory, after: &[PromptMessage], start: usize,
    raw: &mut OwnedVec<(usize, Value)>, b: &Budget) -> Result<(), StageError> {
    let mut typed = false;
    for i in 0..before.len() {
        if matches!(before.meta(i, b)?.raw_memo, Some(Value::Number(_) | Value::Bool(_))) {
            typed = true;
            break;
        }
    }
    if !typed { return Ok(()); }
    #[derive(Clone, Copy)]
    enum Match { Unseen, At(usize), Ambiguous }
    type Candidate<'a> = ((&'a str, Role, &'a str), std::cell::Cell<Match>);
    let _charge = b.reserve_owned(after.len().saturating_mul(4 * std::mem::size_of::<Candidate<'_>>()))?;
    let mut origins = HashMap::new();
    origins.try_reserve(after.len()).map_err(|_| StageError::Limit("allocation".into()))?;
    for row in after {
        if let Some(key) = memo_origin_key(row) {
            b.work(key.0.len().saturating_add(key.2.len()))?;
            origins.insert(key, std::cell::Cell::new(Match::Unseen));
        }
    }
    for i in 0..before.len() {
        let row = before.row(i, b)?;
        let Some(key) = memo_origin_key(&row) else { continue };
        b.work(key.0.len().saturating_add(key.2.len()))?;
        if let Some(origin) = origins.get(&key) {
            origin.set(match origin.get() { Match::Unseen => Match::At(i), _ => Match::Ambiguous });
        }
    }
    for (i, row) in after.iter().enumerate() {
        let Some(key) = memo_origin_key(row) else { continue };
        b.work(key.0.len().saturating_add(key.2.len()))?;
        if let Some(Match::At(pos)) = origins.get(&key).map(std::cell::Cell::get) {
            if let Some(value @ (Value::Bool(_) | Value::Number(_))) = before.meta(pos, b)?.raw_memo {
                raw.push((start + i, value))?;
            }
        }
    }
    Ok(())
}

// Memory returns a new array. Only an unchanged message with a unique memo, role and content has a known origin.
fn keep_memory_memos<'a>(prompt: &Prompt, before: &[usize], after: &[PromptMessage], raw_memos: &mut OwnedVec<(usize, &'a Value)>,
    budget: &Budget) -> Result<(), StageError> {
    if raw_memos.as_slice().is_empty() { return Ok(()); }
    let count = raw_memos.as_slice().len();
    let _charge = budget.reserve_owned(count.saturating_mul(4 * std::mem::size_of::<((&str, Role, &str), Option<(usize, &Value)>)>()))?;
    let mut origins = HashMap::new();
    origins.try_reserve(count).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
    for &(index, raw) in raw_memos.as_slice() {
        if !matches!(raw, Value::Number(_) | Value::Bool(_)) { continue; }
        if let Some(key) = memo_origin_key(&prompt.arena[index]) {
            budget.work(key.0.len().saturating_add(key.2.len()))?;
            origins.insert(key, Some((index, raw)));
        }
    }
    for &index in before {
        let Some(key) = memo_origin_key(&prompt.arena[index]) else { continue; };
        budget.work(key.0.len().saturating_add(key.2.len()))?;
        if let Some(origin) = origins.get_mut(&key) {
            if origin.is_some_and(|(old, _)| old != index) { *origin = None; }
        }
    }
    for (position, message) in after.iter().enumerate() {
        let Some(key) = memo_origin_key(message) else { continue; };
        budget.work(key.0.len().saturating_add(key.2.len()))?;
        if let Some(Some((_, raw))) = origins.get(&key).copied() {
            raw_memos.push((prompt.arena.len() + position, raw))?;
        }
    }
    Ok(())
}

// `runLuaEditTrigger(currentChar, 'editRequest', formated)`: the host runs every Lua listener in order and answers with
// the final array. TS keeps the array it passed when a listener throws or nothing is returned.
async fn edit_request(ctx: &mut Ctx, prompt: &mut Prompt, formated: &[usize], raw_memos: &[(usize, &Value)],
    merges_system: bool) -> Result<Option<Vec<usize>>, StageError> {
    let budget = ctx.budget();
    let mut payload = OwnedVec::new(&budget)?;
    for index in formated {
        let entry = &prompt.arena[*index];
        let mut message = entry.to_value(&budget)?;
        // A systemized row removed its memo. Models with system merging can also combine another row's content.
        if entry.memo.is_some() && !(merges_system && entry.role == Role::System) {
            if let Ok(at) = raw_memos.binary_search_by_key(index, |(index, _)| *index) {
                let raw = raw_memos[at].1;
                if matches!(raw, Value::Number(_) | Value::Bool(_)) {
                    message.define(Text::from_str("memo", &budget)?, copy(raw, &budget)?, &budget)?;
                }
            }
        }
        payload.push(message)?;
    }
    match run_edit_request(ctx, Value::Array(payload)).await? {
        Value::Undefined | Value::Null => Ok(None),
        Value::Array(values) => {
            let budget = ctx.budget();
            let mut output = Vec::with_capacity(values.as_slice().len());
            for value in values.as_slice() {
                let mut value = copy(value, &budget)?;
                if let Some(memo @ (Value::Number(_) | Value::Bool(_))) = value.get(b"memo", &budget)? {
                    let projected = memo.stored_text(&budget)?.map_or(Value::Undefined, Value::Text);
                    value.define(Text::from_str("memo", &budget)?, projected, &budget)?;
                }
                let message = PromptMessage::from_request_value(value, &budget)?;
                // `requestChatData` unescapes every content first, which fails for one that is not text.
                if message.own_content().is_some() { return Err(risunest_ir::Error::Type { operation: "prompt-message-content" }.into()); }
                output.push(prompt.add(message));
            }
            Ok(Some(output))
        }
        _ => Err(invalid("editRequest")),
    }
}

async fn run_edit_request(ctx: &mut Ctx, payload: Value) -> Result<Value, StageError> {
    // The listeners read the current chat through an access (`scriptings.ts:1903-1909`), which holds every write the
    // send has made; `Ctx::host` adds them to the view.
    let request = HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode: LuaMode::EditRequest, payload,
        view: LuaView::default() };
    let wait = TriggerWait { edits: None, ..ctx.trigger_wait()? };
    let call = ctx.host(request)?;
    lock(&ctx.shared).trigger = Some(wait);
    let reply = call.await;
    ctx.observe(false)?;
    let (value, effects) = match reply {
        // `runLuaEditTriggerBatch` reads only `res`; it commits edits but does not read `stopSending`.
        HostReply::Lua(LuaReply { value, effects, .. }) => (value, effects),
        HostReply::Value(value) => (value, Vec::new()),
        HostReply::Failed { .. } => (Value::Undefined, Vec::new()),
        HostReply::Unsupported(name) => return Err(StageError::Unsupported(name)),
        HostReply::Cancelled => return Err(StageError::Cancelled),
        _ => return Err(invalid("editRequest")),
    };
    ctx.absorb(effects, false)?;
    Ok(value)
}

/// UTF-16 string operations with the JS semantics the preparation relies on.
pub(crate) mod js {
    use risunest_ir::stage::StageError;
    use risunest_ir::{Budget, Text, Value};

    pub(crate) type S = Vec<u16>;

    pub(crate) fn s(text: &str) -> S { text.encode_utf16().collect() }
    pub(crate) fn units(text: &Text, budget: &Budget) -> Result<S, StageError> {
        budget.work(text.len_units())?;
        Ok(text.units().collect())
    }
    pub(crate) fn text(units: &[u16], budget: &Budget) -> Result<Text, StageError> { Ok(Text::from_units(units, budget)?) }
    pub(crate) fn equals(units: &[u16], text: &str) -> bool { units.iter().copied().eq(text.encode_utf16()) }
    pub(crate) fn is_space(unit: u16) -> bool { risunest_ir::text::is_whitespace(unit) }
    /// What `.` without the `s` flag does not match.
    pub(crate) fn is_line_terminator(unit: u16) -> bool { matches!(unit, 0x0a | 0x0d | 0x2028 | 0x2029) }
    pub(crate) fn trim(units: &[u16], budget: &Budget) -> Result<S, StageError> { self::units(&text(units, budget)?.trim(budget)?, budget) }
    pub(crate) fn trim_start(units: &[u16], budget: &Budget) -> Result<S, StageError> {
        self::units(&text(units, budget)?.trim_start(budget)?, budget)
    }
    pub(crate) fn stored_units(value: Option<&Value>, budget: &Budget) -> Result<S, StageError> {
        if let Some(Value::Text(text)) = value { return units(text, budget); }
        value.unwrap_or(&Value::Undefined).stored_text(budget)?.as_ref().map_or(Ok(Vec::new()), |text| units(text, budget))
    }
    pub(crate) fn find(units: &[u16], needle: &[u16], from: usize) -> Option<usize> {
        if needle.is_empty() { return (from <= units.len()).then_some(from); }
        if needle.len() > units.len() { return None; }
        (from..=units.len() - needle.len()).find(|index| units[*index..].starts_with(needle))
    }
    pub(crate) fn concat(parts: &[&[u16]]) -> S { parts.iter().flat_map(|part| part.iter().copied()).collect() }

    // GetSubstitution for a string pattern, which has no capture groups: `$1` and `$<` stay literal.
    fn substitute(output: &mut S, replacement: &[u16], units: &[u16], at: usize, length: usize) {
        let mut index = 0;
        while index < replacement.len() {
            if replacement[index] == 0x24 && index + 1 < replacement.len() {
                let insert: Option<&[u16]> = match replacement[index + 1] {
                    0x24 => Some(&[0x24]),
                    0x26 => Some(&units[at..at + length]),
                    0x60 => Some(&units[..at]),
                    0x27 => Some(&units[at + length..]),
                    _ => None,
                };
                if let Some(insert) = insert {
                    output.extend_from_slice(insert);
                    index += 2;
                    continue;
                }
            }
            output.push(replacement[index]);
            index += 1;
        }
    }

    /// `units.replace(pattern, replacement)`, or `replaceAll` with `all`, for a string pattern.
    pub(crate) fn replace(units: &[u16], pattern: &[u16], replacement: &[u16], all: bool, budget: &Budget) -> Result<S, StageError> {
        budget.work(units.len() + replacement.len())?;
        let mut output = Vec::with_capacity(units.len());
        if pattern.is_empty() {
            for at in 0..=units.len() {
                if all || at == 0 {
                    budget.work(replacement.len())?;
                    substitute(&mut output, replacement, units, at, 0);
                }
                if let Some(unit) = units.get(at) { output.push(*unit); }
            }
            return Ok(output);
        }
        let mut last = 0;
        while let Some(at) = find(units, pattern, last) {
            budget.work(replacement.len())?;
            output.extend_from_slice(&units[last..at]);
            substitute(&mut output, replacement, units, at, pattern.len());
            last = at + pattern.len();
            if !all { break; }
        }
        output.extend_from_slice(&units[last..]);
        Ok(output)
    }

    /// `String.prototype.toLocaleLowerCase()` under a locale without special casing rules. An isolated surrogate is
    /// neither cased nor case-ignorable, so it ends the context Final_Sigma reads: each well-formed run is lowered on
    /// its own and the surrogate is kept.
    pub(crate) fn lower(units: &[u16], budget: &Budget) -> Result<S, StageError> {
        budget.work(units.len())?;
        let mut output = Vec::with_capacity(units.len());
        let mut run = String::new();
        for unit in char::decode_utf16(units.iter().copied()) {
            match unit {
                Ok(character) => run.push(character),
                Err(error) => {
                    output.extend(run.to_lowercase().encode_utf16());
                    run.clear();
                    output.push(error.unpaired_surrogate());
                }
            }
        }
        output.extend(run.to_lowercase().encode_utf16());
        Ok(output)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn string_replacement_follows_get_substitution() {
            let budget = crate::machine::tests::budget();
            let replace = |units: &str, pattern: &str, replacement: &str, all: bool| {
                String::from_utf16(&replace(&s(units), &s(pattern), &s(replacement), all, &budget).unwrap()).unwrap()
            };
            assert_eq!(replace("a{{slot}}b{{slot}}", "{{slot}}", "[$&|$`|$'|$$|$1]", false), "a[{{slot}}|a|b{{slot}}|$|$1]b{{slot}}");
            assert_eq!(replace("xox", "o", "$", true), "x$x");
            assert_eq!(replace("aaa", "a", "b", true), "bbb");
        }

        #[test]
        fn lowering_keeps_final_sigma_around_isolated_surrogates() {
            let budget = crate::machine::tests::budget();
            let lowered = |units: &[u16]| lower(units, &budget).unwrap();
            assert_eq!(lowered(&s("ΑΣ ΑΣΑ")), s("ας ασα"));
            // The surrogate ends the word before it and starts the context after it.
            let mut input = s("ΑΣ");
            input.push(0xd800);
            input.extend(s("ΣΑ"));
            let mut expected = s("ας");
            expected.push(0xd800);
            expected.extend(s("σα"));
            assert_eq!(lowered(&input), expected);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use risunest_ir::history::{HistorySource, HistorySpan, PreparedMeta, Projection};
    use risunest_ir::stage::{InlayAnswer, InlayMedia, InlayRead, LuaCall, LuaDeadline, MessageEdit, PluginHookKind, ScriptMode, ScriptOutput, TextOutput};
    use risunest_ir::{parse_json, Limits};
    use risunest_records::root::is_text;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::sync::atomic::AtomicBool;

    const SEND_CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/prompt/send.cases.json");
    const SEND_EXPECTED: &str = include_str!("../../../../tests/fixtures/rust-core/prompt/send.expected.json");
    const OLLAMA_CASES: &[u8] = include_bytes!("../../../../tests/fixtures/native-generation/ollama-text.json");
    const OLLAMA_EXPECTED: &str = include_str!("../../../../tests/fixtures/rust-core/prompt/ollama-text.expected.json");
    /// `language.errors.toomuchtoken` in `src/lang/en.ts`.
    const TOO_MUCH_TOKEN: &str = "Error: The minimum required token is greater than the Max Context Size.";

    pub(crate) fn budget() -> Budget {
        let limits = Limits { max_owned_bytes: 1 << 34, max_json_bytes: 1 << 26, max_text_units: 1 << 26, max_values: 1 << 26,
            max_depth: 128, max_work: usize::MAX / 4 };
        Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap()
    }

    // `JSON.stringify` for the comparisons; `undefined` prints as a marker JSON cannot hold.
    fn stringify(value: &Value, budget: &Budget) -> String {
        risunest_ir::json::stringify(value, budget).unwrap()
            .map_or_else(|| "<undefined>".into(), |text| String::from_utf16(&text.units().collect::<Vec<_>>()).unwrap())
    }
    fn number(value: f64, budget: &Budget) -> String { stringify(&Value::Number(value), budget) }
    fn units_value(units: &[u16], budget: &Budget) -> Value { Value::Text(Text::from_units(units, budget).unwrap()) }

    // `risuUnescape`, which `requestChatData` applies before the provider sees the array.
    fn unescape(text: &Text) -> Vec<u16> {
        const REPLACEMENTS: [&str; 8] = ["{", "}", "(", ")", "&lt;", "&gt;", ":", ";"];
        let mut output = Vec::with_capacity(text.len_units());
        for unit in text.units() {
            match unit { 0xe9b8..=0xe9bf => output.extend(REPLACEMENTS[usize::from(unit - 0xe9b8)].encode_utf16()), _ => output.push(unit) }
        }
        output
    }

    // The request view of the prompt array: each `OpenAIChat` in the canonical key order, after `risuUnescape`.
    fn request_view(messages: &[PromptMessage], ollama: bool, budget: &Budget) -> String {
        let key = |name: &str| Text::from_str(name, budget).unwrap();
        let texts = |values: &[Text]| {
            let mut array = OwnedVec::new(budget).unwrap();
            for value in values { array.push(Value::Text(value.copy(budget).unwrap())).unwrap(); }
            Value::Array(array)
        };
        let mut array = OwnedVec::new(budget).unwrap();
        for message in messages {
            let mut entry = Value::Object(OwnedVec::new(budget).unwrap());
            entry.define(key("role"), units_value(&js::s(role_name(message.role)), budget), budget).unwrap();
            entry.define(key("content"), units_value(&unescape(&message.content), budget), budget).unwrap();
            if !ollama {
                for (name, value) in [("name", &message.name), ("memo", &message.memo)] {
                    if let Some(value) = value { entry.define(key(name), Value::Text(value.copy(budget).unwrap()), budget).unwrap(); }
                }
                if let Some(attr) = &message.attr { entry.define(key("attr"), texts(attr), budget).unwrap(); }
                assert!(message.extra.is_empty());
                if let Some(media) = &message.multimodals {
                    let mut entries = OwnedVec::new(budget).unwrap();
                    for item in media { entries.push(item.to_value(budget).unwrap()).unwrap(); }
                    entry.define(key("multimodals"), Value::Array(entries), budget).unwrap();
                }
                if let Some(thoughts) = &message.thoughts { entry.define(key("thoughts"), texts(thoughts), budget).unwrap(); }
                for (name, value) in [("removable", message.removable), ("cachePoint", message.cache_point)] {
                    if let Some(value) = value { entry.define(key(name), Value::Bool(value), budget).unwrap(); }
                }
            }
            array.push(entry).unwrap();
        }
        stringify(&Value::Array(array), budget)
    }

    fn get<'a>(value: &'a Value, key: &str, budget: &Budget) -> Option<&'a Value> {
        value.get(key.as_bytes(), budget).unwrap().filter(|value| !matches!(value, Value::Undefined))
    }
    fn at<'a>(value: &'a Value, key: &str, budget: &Budget) -> &'a Value {
        get(value, key, budget).unwrap_or_else(|| panic!("missing {key}"))
    }
    fn string(value: &Value) -> String {
        match value { Value::Text(text) => String::from_utf16(&text.units().collect::<Vec<_>>()).unwrap(), _ => panic!("not a string") }
    }
    fn hex(bytes: &[u8]) -> String { bytes.iter().fold(String::new(), |mut text, byte| { write!(text, "{byte:02x}").unwrap(); text }) }

    // Later cases store only their differences from the first case's root.
    fn case_root(base: &Value, database: &Value, budget: &Budget) -> Value {
        if let Some(root) = get(database, "root", budget) { return copy(root, budget).unwrap(); }
        let changes = at(database, "rootChanges", budget);
        let mut root = copy(base, budget).unwrap();
        for (key, value) in at(changes, "set", budget).object().unwrap() {
            root.define(key.copy(budget).unwrap(), copy(value, budget).unwrap(), budget).unwrap();
        }
        let removed = at(changes, "removed", budget).array().unwrap();
        let Value::Object(entries) = &root else { panic!("root") };
        let mut next = OwnedVec::new(budget).unwrap();
        for (name, value) in entries.as_slice() {
            if removed.iter().any(|key| matches!(key, Value::Text(key) if key.equals(name))) { continue; }
            next.push((name.copy(budget).unwrap(), copy(value, budget).unwrap())).unwrap();
        }
        Value::Object(next)
    }

    /// CBS for inputs without CBS: `{{char}}`, the `{{slot}}` placeholder TS fills after parsing, and a literal
    /// `{{setvar::name::value}}` under `runVar`; anything else that starts CBS syntax is refused.
    struct LiteralText { name: Vec<u16> }
    impl TextProcessor for LiteralText {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            let units: Vec<u16> = input.units().collect();
            let mut output = Vec::with_capacity(units.len());
            let mut effects = Vec::new();
            let mut index = 0;
            while index < units.len() {
                let rest = &units[index..];
                if rest.starts_with(&js::s("{{char}}")) { output.extend_from_slice(&self.name); index += 8; continue; }
                if rest.starts_with(&js::s("{{slot}}")) { output.extend_from_slice(&rest[..8]); index += 8; continue; }
                if context.run_var && rest.starts_with(&js::s("{{setvar::")) {
                    let args = &rest[10..];
                    let end = js::find(args, &js::s("}}"), 0).ok_or_else(|| unsupported("cbs"))?;
                    let split = js::find(&args[..end], &js::s("::"), 0).ok_or_else(|| unsupported("cbs"))?;
                    let (name, value) = (&args[..split], &args[split + 2..end]);
                    if [name, value].iter().any(|part| js::find(part, &js::s("{{"), 0).is_some() || js::find(part, &js::s("::"), 0).is_some()) {
                        return Err(unsupported("cbs"));
                    }
                    effects.push(Effect::ChatVariable { name: Text::from_units(name, budget)?, value: Value::Text(Text::from_units(value, budget)?) });
                    index += 10 + end + 2;
                    continue;
                }
                let tag = |tag: &str| rest.len() > tag.len() && tag.bytes().zip(&rest[1..]).all(|(tag, unit)| (*unit | 0x20) == u16::from(tag));
                if matches!(rest, [0x7b, 0x7b | 0x23, ..]) || (rest[0] == 0x3c && (tag("user>") || tag("char>") || tag("bot>"))) {
                    return Err(StageError::Unsupported(Cow::Borrowed("cbs")));
                }
                output.push(units[index]);
                index += 1;
            }
            Ok(TextOutput { text: Text::from_units(&output, budget)?, effects })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    /// The regex scripts of the `regex-*` Ollama cases, which the route runs through its regex runner.
    struct NoRegex;
    impl ScriptRunner for NoRegex {
        fn run(&mut self, _: ScriptRequest, _: &Budget) -> Result<Step<ScriptOutput>, StageError> { Err(unsupported("regex")) }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<ScriptOutput>, StageError> { Err(invalid("resume")) }
    }

    /// The literal text of a window case. Its scripts read the chat through their own CBS, which gets every change too.
    struct WindowText { literal: LiteralText, scripts: PlacementText }
    impl TextProcessor for WindowText {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            self.literal.process(input, context, budget)
        }
        fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
            self.literal.apply(effect, budget)?;
            self.scripts.apply(effect, budget)
        }
    }

    fn window_scripts(input: &PromptInput, budget: &Budget) -> (PlacementText, Box<dyn ScriptRunner + Send>) {
        use risunest_cbs_experimental::cbs::processor::{Character, Chat, Database, Processor, Snapshot, Source};
        use risunest_regex::{cache::ResultLimits, runner::{Runner, ScriptRunnerConfig}, script::CustomScript};
        let scripts = at(&input.character, "customscript", budget).array().unwrap().iter()
            .map(|script| CustomScript::from_value(script, budget).unwrap()).collect();
        let character = Character {
            id: string(at(&input.character, "chaId", budget)).encode_utf16().collect(),
            chat: Chat {
                id: Some(string(at(&input.conversation, "id", budget)).encode_utf16().collect()),
                window_start: input.history_start,
                messages: at(&input.conversation, "message", budget).array().unwrap().iter()
                    .map(|row| copy(row, budget).unwrap()).collect(),
                ..Chat::default()
            },
            ..Character::default()
        };
        let source = Source::Database(Box::new(Database { character: Some(character), ..Database::default() }));
        let processor = Processor::new(Snapshot { source, ..Snapshot::default() }, risunest_ir::rng::Tape::new(Vec::new()));
        let processor = PlacementText(Arc::new(Mutex::new(Box::new(processor))));
        let mut config = ScriptRunnerConfig::new(scripts);
        config.result_cache = true;
        (processor.clone(), Box::new(Runner::new(config, processor, ResultLimits::NORMAL)))
    }

    /// `processScriptFull` with no scripts and `hooks` plugin `editprocess` hooks: a string reply replaces the text,
    /// a nullish one keeps it.
    struct HookScripts { hooks: usize, pending: Option<(usize, Text)> }
    impl HookScripts {
        fn next(&mut self, index: usize, text: Text, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
            if index == self.hooks { return Ok(Step::Done(ScriptOutput { text, emotion_changed: false, effects: Vec::new() })); }
            let payload = Value::Text(text.copy(budget)?);
            self.pending = Some((index, text));
            Ok(Step::NeedsHost(HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditProcess), payload }))
        }
    }
    impl ScriptRunner for HookScripts {
        fn run(&mut self, request: ScriptRequest, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
            assert_eq!(request.mode, ScriptMode::EditProcess);
            self.next(0, request.input, budget)
        }
        fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
            let (index, text) = self.pending.take().ok_or_else(|| invalid("resume"))?;
            let text = match reply {
                HostReply::Value(Value::Text(next)) => next,
                HostReply::Value(Value::Null | Value::Undefined) => text,
                _ => return Err(invalid("hook reply")),
            };
            self.next(index + 1, text, budget)
        }
    }

    struct NoLore;
    impl LoreSelector for NoLore {
        fn select(&mut self, _: &Budget) -> Result<Step<LoreOutput>, StageError> {
            Ok(Step::Done(LoreOutput { fragments: Vec::new(), effects: Vec::new(), match_log: Vec::new() }))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<LoreOutput>, StageError> { Err(invalid("resume")) }
    }

    /// The `chatId` of an appended message; the `send.cases.json` trigger rows append none.
    struct NoIds;
    impl risunest_triggers::input::MessageIds for NoIds {
        fn next_id(&mut self, _: &Budget) -> Result<Text, StageError> { Err(unsupported("message-id")) }
    }

    /// `runTrigger(char, 'start')` through the real `risunest_triggers::runner::TriggerRun`: the scoped CBS processor
    /// over the case's records (as `risuChatParser` reads them), the regex pattern engine, the plugin counter and an
    /// empty `Math.random` tape, since no trigger row draws. The runner reads the records the machine holds and gets
    /// every earlier change through `TriggerRunner::apply`, as the machine feeds it.
    fn start_triggers(input: &PromptInput, budget: &Budget) -> Box<dyn TriggerRunner + Send> {
        use risunest_tokenizer::counter::{ChatAccounting, Counter};
        use risunest_tokenizer::id::TokenizerId;
        start_triggers_with(input, budget, Counter::new(TokenizerId::Plugin, ChatAccounting::default()), NoIds)
    }

    /// [`start_triggers`] counting with `counter` and drawing appended message IDs from `ids`.
    fn start_triggers_with<C, I>(input: &PromptInput, budget: &Budget, counter: C, ids: I) -> Box<dyn TriggerRunner + Send>
    where C: TokenCounter + Send + 'static, I: risunest_triggers::input::MessageIds + Send + 'static {
        use risunest_cbs_experimental::cbs::processor::{Character as CbsCharacter, Chat, Database, Processor, Snapshot, Source};
        use risunest_triggers::input::TriggerInput;
        use risunest_triggers::runner::TriggerRun;
        let text = |record: &Value, key: &str| match get(record, key, budget) {
            Some(Value::Text(text)) => Some(text.units().collect::<Vec<u16>>()), _ => None,
        };
        let (character, conversation) = (&input.character, &input.conversation);
        // The owner reads the effective preset over the stored root mirrors: its `templateDefaultVariables` and the
        // `moduleIntergration` that selects the modules.
        let settings = Settings::derive(Root::new(&input.root).unwrap(), input.preset.as_ref().map(|preset| Preset::new(preset).unwrap()),
            budget).unwrap();
        let mut root = copy(&input.root, budget).unwrap();
        if let Some(template) = settings.get("templateDefaultVariables", budget).unwrap() {
            root.define(Text::from_str("templateDefaultVariables", budget).unwrap(), copy(template, budget).unwrap(), budget).unwrap();
        }
        let sources = risunest_records::modules::ModuleSources::for_conversation(&input.root, character, conversation, budget).unwrap();
        let modules = SelectedModules::capture(&sources, settings.get("moduleIntergration", budget).unwrap(), budget).unwrap();
        let mut variables = HashMap::new();
        for (key, value) in get(conversation, "scriptstate", budget).and_then(Value::object).unwrap_or(&[]) {
            let key: Vec<u16> = key.units().collect();
            if key.first() != Some(&u16::from(b'$')) || matches!(value, Value::Null | Value::Undefined) { continue; }
            variables.insert(key[1..].to_vec(), value.to_text(budget).unwrap().units().collect());
        }
        let binding = risunest_records::author_note::Binding::from_records(&input.root, conversation, budget).unwrap();
        let note = risunest_records::author_note::resolve(binding.as_ref(), get(conversation, "note", budget), budget)
            .unwrap().map(|note| copy(note, budget).unwrap());
        let snapshot = Database {
            character: Some(CbsCharacter {
                id: text(character, "chaId").unwrap_or_default(),
                name: text(character, "name").unwrap_or_default(),
                first_message: text(character, "firstMessage"),
                alternate_greetings: get(character, "alternateGreetings", budget).and_then(Value::array).unwrap_or_default().iter()
                    .filter_map(|greeting| if let Value::Text(text) = greeting { Some(text.units().collect()) } else { None }).collect(),
                default_variables: text(character, "defaultVariables").unwrap_or_default(),
                chat: Chat {
                    id: text(conversation, "id"),
                    window_start: input.history_start,
                    first_message_index: match get(conversation, "fmIndex", budget) { Some(Value::Number(index)) => *index, _ => -1.0 },
                    note,
                    variables,
                    messages: get(conversation, "message", budget).and_then(Value::array).unwrap_or_default().iter()
                        .map(|row| copy(row, budget).unwrap()).collect(),
                    ..Chat::default()
                },
                ..CbsCharacter::default()
            }),
            template_default_variables: text(&root, "templateDefaultVariables").unwrap_or_default(),
            ..Database::default()
        };
        let processor = Processor::new(Snapshot { user: text(&input.root, "username").unwrap_or_default(),
            source: Source::Database(Box::new(snapshot)), ..Snapshot::default() }, risunest_ir::rng::Tape::new(Vec::new()));
        // The send rows were captured on Node 24.12 (Unicode 16).
        let mut triggers = TriggerInput::from_records_with_modules(&root, character, conversation, &modules, budget).unwrap();
        triggers.history_start = input.history_start.unwrap_or(0);
        Box::new(TriggerRun::new(triggers, processor, counter, risunest_regex::engine::JsPatternEngine::default(),
            risunest_ir::rng::Tape::new(Vec::new()), ids))
    }

    struct NoMemory;
    impl MemoryStage for NoMemory {
        fn run(&mut self, _: MemoryInput, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(unsupported("memory")) }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("resume")) }
    }

    /// `tokenizeChat` over recorded counts: the built-in tokenizer's counts from the oracle, or the plugin tokenizer
    /// through the host, remembered per text when `useTokenizerCaching` is on.
    struct RecordedTokens {
        builtin: Option<HashMap<Vec<u16>, u32>>,
        memo: Option<HashMap<Vec<u16>, u32>>,
        accounting: risunest_tokenizer::counter::ChatAccounting,
        pending: Option<(Vec<Vec<u16>>, usize, u32)>,
    }
    impl RecordedTokens {
        fn advance(&mut self, texts: Vec<Vec<u16>>, mut next: usize, mut total: u32, budget: &Budget) -> Result<Step<u32>, StageError> {
            while let Some(text) = texts.get(next) {
                let known = match (&self.builtin, &self.memo) {
                    (Some(builtin), _) => Some(builtin.get(text).copied().or(text.is_empty().then_some(0)).ok_or_else(|| {
                        StageError::Invalid(Cow::Owned(format!("no recorded count for {:?}", String::from_utf16_lossy(text))))
                    })?),
                    (None, Some(memo)) => memo.get(text).copied(),
                    (None, None) => None,
                };
                let Some(count) = known else {
                    let request = HostRequest::PluginTokenizer { text: Text::from_units(text, budget)? };
                    self.pending = Some((texts, next, total));
                    return Ok(Step::NeedsHost(request));
                };
                total += count;
                next += 1;
            }
            Ok(Step::Done(total))
        }
    }
    impl TokenCounter for RecordedTokens {
        fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
            let message = match input {
                // `tokenize(text)`, which counts a trigger's system prompts and its `v2Tokenize` texts.
                TokenInput::Text(text) => return self.advance(vec![text.units().collect()], 0, 0, budget),
                TokenInput::Message(message) => message,
                _ => return Err(invalid("token input")),
            };
            let mut texts = vec![message.content.units().collect::<Vec<_>>()];
            let mut total = self.accounting.additional_tokens;
            for media in message.multimodals.iter().flatten() {
                total += risunest_tokenizer::counter::multimodal_tokens(&self.accounting, media) as u32;
            }
            if let Some(name) = message.name.as_ref().filter(|name| self.accounting.use_name && name.len_units() != 0) {
                texts.push(name.units().collect());
                total += 1;
            }
            self.advance(texts, 0, total, budget)
        }
        fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<u32>, StageError> {
            let (texts, next, total) = self.pending.take().ok_or_else(|| invalid("resume"))?;
            let HostReply::Tokens(ids) = reply else { return Err(invalid("tokenizer reply")) };
            let count = ids.len() as u32;
            if let Some(memo) = &mut self.memo { memo.insert(texts[next].clone(), count); }
            self.advance(texts, next + 1, total + count, budget)
        }
    }

    #[derive(Clone)]
    struct PlacementRng(Arc<Mutex<risunest_ir::rng::Tape>>);
    impl risunest_ir::rng::Rng for PlacementRng {
        fn random(&mut self) -> Result<f64, risunest_ir::Error> {
            risunest_ir::rng::Rng::random(&mut *self.0.lock().unwrap())
        }
    }

    #[derive(Clone)]
    struct PlacementText(Arc<Mutex<Box<dyn TextProcessor + Send>>>);
    impl TextProcessor for PlacementText {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            self.0.lock().unwrap().process(input, context, budget)
        }
        fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
            self.0.lock().unwrap().apply(effect, budget)
        }
    }

    // Only the CBS fields read by the synthetic placement and asset cases.
    fn replay_snapshot(input: &PromptInput, budget: &Budget) -> risunest_cbs_experimental::cbs::processor::Snapshot {
        use risunest_cbs_experimental::cbs::processor::{AssetEntries, Character as CbsCharacter, Chat, Database, Snapshot, Source};
        let text_field = |record: &Value, key| match get(record, key, budget) {
            Some(Value::Text(text)) => text.units().collect(), _ => Vec::new(),
        };
        let entries = |key| get(&input.character, key, budget).and_then(Value::array)
            .map(|rows| rows.iter().map(|row| copy(row, budget).unwrap()).collect::<Vec<_>>());
        let character = CbsCharacter {
            prebuilt_asset_command: Character::new(&input.character).unwrap().truthy("prebuiltAssetCommand", budget).unwrap(),
            additional_assets: entries("additionalAssets").map(AssetEntries::Loaded), prebuilt_asset_exclude: entries("prebuiltAssetExclude"),
            id: text_field(&input.character, "chaId"), name: text_field(&input.character, "name"),
            nickname: text_field(&input.character, "nickname"),
            chat: Chat { id: Some(text_field(&input.conversation, "id")), ..Chat::default() },
            ..CbsCharacter::default()
        };
        Snapshot { user: text_field(&input.root, "username"),
            source: Source::Database(Box::new(Database { character: Some(character), ..Database::default() })),
            ..Snapshot::default() }
    }

    // Synthetic placement cases use literal fields, char/user, and random. This captures those CBS reads while the
    // real processor, selector and tokenizer execute together; it is not an application snapshot adapter.
    fn placement_stages(replay: &mut Replay, params: &Value, budget: &Budget) {
        use risunest_cbs_experimental::cbs::processor::Processor;
        use risunest_tokenizer::counter::{ChatAccounting, Counter};
        use risunest_tokenizer::id::TokenizerId;
        // The cases of a model with its own tokenizer keep the counts recorded for it. Their lore is far below its token
        // budget, so what the selector counts decides nothing.
        let recorded = is_text(get(params, "capture", budget), "replacer");
        assert!(recorded || is_text(get(params, "tokenizer", budget), "cl100k_base"));
        let values = get(params, "random", budget).and_then(Value::array).unwrap_or_default().iter().map(|value| {
            let Value::Number(value) = value else { panic!("random draw") };
            *value
        }).collect();
        let rng = PlacementRng(Arc::new(Mutex::new(risunest_ir::rng::Tape::new(values))));
        let snapshot = replay_snapshot(&replay.input, budget);
        let text = PlacementText(Arc::new(Mutex::new(Box::new(Processor::new(snapshot, rng.clone())))));
        let input = risunest_lorebook::selector::LoreInput::from_records(&replay.input.root, &replay.input.character,
            &replay.input.conversation, budget).unwrap();
        replay.stages.lore = Box::new(risunest_lorebook::selector::LoreSelection::new(input, text.clone(),
            Counter::new(TokenizerId::Cl100kBase, ChatAccounting::default()), risunest_regex::engine::JsPatternEngine::default(), rng));
        replay.stages.text = Box::new(text);
        if !recorded {
            let settings = Settings::derive(Root::new(&replay.input.root).unwrap(),
                replay.input.preset.as_ref().map(|preset| Preset::new(preset).unwrap()), budget).unwrap();
            let accounting = accounting::message_accounting(&settings, budget).unwrap();
            replay.stages.tokens = Box::new(Counter::new(TokenizerId::Cl100kBase, ChatAccounting {
                additional_tokens: accounting.additional_tokens, use_name: accounting.use_name, ..ChatAccounting::default()
            }));
        }
        // The selector owns the original lore input; production PromptInput admission remains closed.
        set(&mut replay.input.character, "globalLore", "[]", budget);
        set(&mut replay.input.conversation, "localLore", "[]", budget);
    }

    /// One recorded case as the machine reads it.
    struct Replay {
        input: PromptInput,
        stages: PromptStages,
        stored_last_memory: String,
        stored_scriptstate: Option<Value>,
        stored_messages: Value,
    }

    fn replay_case(result: &Value, base_root: &Value, params: &Value, ollama: bool, budget: &Budget) -> Replay {
        let database = at(result, "database", budget);
        let root = case_root(base_root, database, budget);
        let preset = at(database, "preset", budget);
        // The Send oracle records the applied preset, which may differ from the GUI selection.
        let found = !ollama || risunest_records::preset::selected(Root::new(&root).unwrap(), std::slice::from_ref(preset), budget).unwrap().is_some();
        let preset = found.then(|| copy(preset, budget).unwrap());
        let character = copy(at(database, "character", budget), budget).unwrap();
        let conversation = copy(at(database, "conversation", budget), budget).unwrap();
        let settings = Settings::derive(Root::new(&root).unwrap(), preset.as_ref().map(|preset| Preset::new(preset).unwrap()), budget).unwrap();
        let tokenizer = get(params, "tokenizer", budget);
        let plugin = !ollama && is_text(settings.get("aiModel", budget).unwrap(), "custom") && (tokenizer.is_none() || is_text(tokenizer, "plugin"));
        let mut recorded = HashMap::new();
        for entry in at(result, "tokens", budget).array().unwrap() {
            let pair = entry.array().unwrap();
            let Value::Number(count) = pair[1] else { panic!("count") };
            recorded.insert(js::units(match &pair[0] { Value::Text(text) => text, _ => panic!("text") }, budget).unwrap(), count as u32);
        }
        // An Ollama trigger counts its texts with the built-in tokenizer the oracle recorded.
        let trigger_tokens = ollama.then(|| RecordedTokens { builtin: Some(recorded.clone()), memo: None,
            accounting: Default::default(), pending: None });
        let accounting = accounting::message_accounting(&settings, budget).unwrap();
        let tokens = RecordedTokens {
            builtin: (!plugin).then_some(recorded),
            memo: (plugin && settings.truthy("useTokenizerCaching", budget).unwrap()).then(HashMap::new),
            accounting: risunest_tokenizer::counter::ChatAccounting {
                additional_tokens: accounting.additional_tokens, use_name: accounting.use_name,
                inlay_images: matches!(get(result, "imageInput", budget), Some(Value::Bool(true))),
                low_vision_quality: is_text(settings.get("gptVisionQuality", budget).unwrap(), "low"),
            },
            pending: None,
        };
        let name = js::units(&Character::new(&character).unwrap().display_name(budget).unwrap(), budget).unwrap();
        let hooks = get(params, "hooks", budget).and_then(Value::array).map_or(0, <[Value]>::len);
        let stored_last_memory = get(&conversation, "lastMemory", budget).map_or("null".into(), |value| stringify(value, budget));
        let stored_scriptstate = get(&conversation, "scriptstate", budget).filter(|value| !matches!(value, Value::Null))
            .map(|value| copy(value, budget).unwrap());
        let stored_messages = copy(at(&conversation, "message", budget), budget).unwrap();
        drop(settings);
        let history_window = get(params, "historyWindow", budget);
        let history_start = history_window.map(|window| match at(window, "start", budget) {
            Value::Number(start) => *start as usize, _ => panic!("history window start"),
        });
        let history_ended_at_all_before = history_window.is_some_and(|window|
            matches!(at(window, "endedAtAllBefore", budget), Value::Bool(true)));
        // The recording's Node 24.12 lowers with Unicode 16 tables under an untailored locale.
        let continue_instruction = matches!(get(params, "continue", budget), Some(Value::Bool(true)));
        let input = PromptInput { assets: Default::default(), history: None, root, preset, character, conversation,
            history_start, history_ended_at_all_before, continue_instruction };
        let (window_text, scripts): (_, Box<dyn ScriptRunner + Send>) = if history_window.is_some() {
            let (text, scripts) = window_scripts(&input, budget);
            (Some(text), scripts)
        } else if is_text(get(params, "decline", budget), "regex") {
            (None, Box::new(NoRegex))
        } else {
            (None, Box::new(HookScripts { hooks, pending: None }))
        };
        let text: Box<dyn TextProcessor + Send> = match window_text {
            Some(scripts) => Box::new(WindowText { literal: LiteralText { name }, scripts }),
            None => Box::new(LiteralText { name }),
        };
        let triggers = match trigger_tokens {
            Some(counter) => start_triggers_with(&input, budget, counter, risunest_triggers::input::RandomIds(risunest_ir::rng::OsEntropy)),
            None => start_triggers(&input, budget),
        };
        let stages = PromptStages {
            additional: None,
            text, scripts, lore: Box::new(NoLore), triggers, memory: Box::new(NoMemory),
            tokens: Box::new(tokens),
        };
        let mut replay = Replay { input, stages, stored_last_memory, stored_scriptstate, stored_messages };
        if matches!(get(params, "lorePlacement", budget), Some(Value::Bool(true))) {
            placement_stages(&mut replay, params, budget);
        } else if Character::new(&replay.input.character).unwrap().truthy("prebuiltAssetCommand", budget).unwrap() {
            use risunest_cbs_experimental::cbs::processor::Processor;
            replay.stages.text = Box::new(Processor::new(replay_snapshot(&replay.input, budget), risunest_ir::rng::Tape::new(Vec::new())));
        } else if matches!(get(params, "inlays", budget), Some(Value::Bool(true))) {
            use risunest_cbs_experimental::cbs::processor::{Processor, Snapshot};
            replay.stages.text = Box::new(Processor::new(Snapshot::default(), risunest_ir::rng::Tape::new(Vec::new())));
        }
        if let Some(supa) = get(result, "supa", budget) {
            replay.stages.memory = Box::new(RecordedMemory(copy(supa, budget).unwrap()));
        }
        replay
    }

    // Replay the recorded Supa boundary. The kept rows must come from the machine, with their media intact.
    struct RecordedMemory(Value);
    impl MemoryStage for RecordedMemory {
        fn run(&mut self, mut input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
            let json = |source: String| serde_json::from_str::<serde_json::Value>(&source).unwrap();
            assert_eq!(json(request_view(&input.chats, false, budget)), json(stringify(at(&self.0, "input", budget), budget)));
            assert_eq!(number(input.current_tokens, budget), stringify(at(&self.0, "tokens", budget), budget));
            let result = at(&self.0, "result", budget);
            let rows = at(result, "chats", budget).array().unwrap();
            let summary = PromptMessage::from_value(copy(&rows[0], budget)?, budget)?;
            assert!(summary.memo.as_ref().unwrap().equals_ascii(b"supaMemory"));
            input.chats.drain(..input.chats.len() + 1 - rows.len());
            input.chats.insert(0, summary);
            let Value::Number(current_tokens) = at(result, "currentTokens", budget) else { panic!("tokens") };
            let last = copy(at(result, "lastId", budget), budget)?;
            Ok(Step::Done(MemoryOutput { chats: input.chats, current_tokens: *current_tokens,
                effects: vec![Effect::ChatField { field: Text::from_str("lastMemory", budget)?, value: last }], error: None }))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("resume")) }
    }

    fn inlay_reply(read: &InlayRead, entry: &Value, budget: &Budget) -> HostReply {
        let (kind, key) = match read {
            InlayRead::Inlay { id } => ("inlay", id),
            InlayRead::AssetImage { path } => ("asset", path),
            _ => panic!("{read:?}"),
        };
        assert!(is_text(get(entry, "kind", budget), kind), "{read:?}");
        assert!(at(entry, "key", budget).to_text(budget).unwrap().equals(key), "{read:?}");
        let answer = at(entry, "answer", budget);
        let data = || at(answer, "data", budget).to_text(budget).unwrap();
        let dimension = |field| match get(answer, field, budget) { Some(Value::Number(value)) => Some(*value), _ => None };
        HostReply::Inlay(match string(at(answer, "type", budget)).as_str() {
            "image" => InlayAnswer::Image { data: data(), width: dimension("width"), height: dimension("height") },
            "audio" => InlayAnswer::Media { kind: InlayMedia::Audio, data: data() },
            "video" => InlayAnswer::Media { kind: InlayMedia::Video, data: data() },
            "signature" => InlayAnswer::Signature { text: data() },
            "caption" => InlayAnswer::Caption { text: data() },
            "missing" => InlayAnswer::Missing,
            other => panic!("{other}"),
        })
    }

    // Runs the machine, answering each host request from the recorded host tape in order.
    fn run(replay: Replay, tape: &[Value], budget: &Budget, problems: &mut Vec<String>) -> Result<PromptOutcome, StageError> {
        let mut machine = PromptMachine::new(replay.input, replay.stages);
        let mut step = machine.start(budget)?;
        let mut used = 0;
        let outcome = loop {
            let request = match step { Step::Done(outcome) => break outcome, Step::NeedsHost(request) => request };
            let entry = tape.get(used);
            used += 1;
            let reply = match (&request, entry) {
                (HostRequest::Inlay(read), Some(entry)) => inlay_reply(read, entry, budget),
                (HostRequest::PluginTokenizer { text }, Some(entry))
                    if is_text(get(entry, "kind", budget), "tokenizer") && at(entry, "text", budget).to_text(budget).unwrap().equals(text) => {
                    let Value::Number(count) = at(entry, "count", budget) else { panic!("count") };
                    HostReply::Tokens(vec![0.0; *count as usize])
                }
                (HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditProcess), payload: Value::Text(input) }, Some(entry))
                    if is_text(get(entry, "kind", budget), "editprocess") && at(entry, "input", budget).to_text(budget).unwrap().equals(input) => {
                    HostReply::Value(copy(at(entry, "output", budget), budget).unwrap())
                }
                _ => {
                    problems.push(format!("host request {request:?} where the tape has {}", entry.map_or("nothing".into(), |entry| stringify(entry, budget))));
                    return Err(invalid("tape"));
                }
            };
            step = machine.resume(reply, budget)?;
        };
        if used != tape.len() { problems.push(format!("{} of {} host tape entries used", used, tape.len())); }
        Ok(outcome)
    }

    fn last_memory(effects: &[Effect], stored: &str, budget: &Budget) -> String {
        effects.iter().rev().find_map(|effect| match effect {
            Effect::ChatField { field, value } if field.equals_ascii(b"lastMemory") => {
                Some(if matches!(value, Value::Undefined) { "null".into() } else { stringify(value, budget) })
            }
            _ => None,
        }).unwrap_or_else(|| stored.to_string())
    }

    // The stored `scriptstate` with the chat variable effects applied as `setChatVar` stores them.
    fn scriptstate(effects: &[Effect], stored: Option<&Value>, budget: &Budget) -> String {
        let mut state = stored.map(|value| copy(value, budget).unwrap());
        for effect in effects {
            let Effect::ChatVariable { name, value } = effect else { continue };
            let state = state.get_or_insert_with(|| Value::Object(OwnedVec::new(budget).unwrap()));
            let key = js::concat(&[&js::s("$"), &js::units(name, budget).unwrap()]);
            state.define(Text::from_units(&key, budget).unwrap(), copy(value, budget).unwrap(), budget).unwrap();
        }
        state.map_or("null".into(), |state| stringify(&state, budget))
    }

    // The data TS leaves in the stored message slots: the stored messages with the message effects applied in order,
    // then the provider's `Synthetic response.` when the send went out, read over the stored length; `null` when unchanged.
    fn rewritten(effects: &[Effect], stored: &Value, sent: bool, continuing: bool, history_start: usize, budget: &Budget) -> String {
        let data = |messages: &[Value]| messages.iter().map(|message| stringify(at(message, "data", budget), budget)).collect::<Vec<_>>();
        let before = data(stored.array().unwrap());
        let mut adopted = Value::Object(OwnedVec::new(budget).unwrap());
        adopted.define(Text::from_str("message", budget).unwrap(), copy(stored, budget).unwrap(), budget).unwrap();
        for effect in effects {
            let message = matches!(effect, Effect::Message(_)) || matches!(effect, Effect::ChatField { field, .. } if field.equals_ascii(b"message"));
            if message { risunest_records::edits::apply_window_conversation_effect(&mut adopted, history_start, effect, budget).unwrap(); }
        }
        let mut after = data(at(&adopted, "message", budget).array().unwrap());
        if sent && continuing {
            let last = after.last_mut().unwrap();
            let mut text = serde_json::from_str::<String>(last).unwrap();
            text.push_str("Synthetic response.");
            *last = serde_json::to_string(&text).unwrap();
        } else if sent { after.push("\"Synthetic response.\"".into()); }
        after.truncate(before.len());
        if after == before { "null".into() } else { format!("[{}]", after.join(",")) }
    }

    fn biases(output: &PromptOutput, budget: &Budget) -> String {
        let mut array = OwnedVec::new(budget).unwrap();
        for (text, weight) in &output.biases {
            let mut pair = OwnedVec::new(budget).unwrap();
            pair.push(Value::Text(text.copy(budget).unwrap())).unwrap();
            pair.push(Value::Number(*weight)).unwrap();
            array.push(Value::Array(pair)).unwrap();
        }
        stringify(&Value::Array(array), budget)
    }

    // Replays every recorded case and returns the case count, the declined count and the mismatches.
    fn replay(expected: &str, cases: &[u8], ollama: bool) -> (usize, usize, Vec<String>) {
        let budget = budget();
        let expected = parse_json(expected, &budget).unwrap();
        // The Ollama fixture may be checked out with CRLF; its digest covers the LF text.
        let source = String::from_utf8(cases.to_vec()).unwrap();
        let source = if ollama { source.replace("\r\n", "\n") } else { source };
        assert_eq!(string(at(&expected, "fixtureSha256", &budget)), hex(&Sha256::digest(source.as_bytes())));
        let params = parse_json(&source, &budget).unwrap();
        let params = at(&params, "cases", &budget).array().unwrap();
        let cases = at(&expected, "cases", &budget).array().unwrap();
        assert_eq!(params.len(), cases.len());
        let base_root = at(at(at(&cases[0], "result", &budget), "database", &budget), "root", &budget);
        let app_composition = ["lore-global-local-state", "lore-template-composition", "lore-inactive-nonempty",
            "lore-all-budget-excluded", "lore-exact-fit-budget", "lore-injection-only", "lore-shared-random-stages", "lore-depth-count-trim",
            "module-selected-order", "module-regex-excluded", "module-only-no-fragments"];
        let composed: Vec<_> = params.iter().filter(|params| matches!(get(params, "observeLore", &budget), Some(Value::Bool(true))))
            .map(|params| string(at(params, "id", &budget))).collect();
        // The trigger rows record TS sends with character or module triggers; their `decline` names the route's refusal,
        // not a decline of this literal replay, which runs them through the real trigger runner.
        let route_triggers = ["trigger-setvar-string", "trigger-setvar-values", "trigger-setvar-conditions", "trigger-locals-loops",
            "trigger-system-prompts", "trigger-author-note", "trigger-nested-runtrigger", "trigger-random-cbs-order", "trigger-tokenize-branch",
            "trigger-template-default-preset", "trigger-lore-then-trigger-var", "trigger-low-level-off", "trigger-triggercode-any-mode",
            "trigger-modifychat", "trigger-cutchat", "trigger-cutchat-allbefore", "trigger-impersonate", "trigger-decline-lua",
            "trigger-decline-command", "trigger-decline-run-llm", "trigger-decline-similarity", "trigger-decline-request-type",
            "trigger-decline-output-type", "trigger-decline-trigger-id", "trigger-decline-module-trigger", "lua-read-after-cbs-setvar",
            "lua-read-earlier-trigger-write", "lua-setchat", "lua-setchatrole", "lua-cutchat", "lua-addchat", "lua-insertchat", "lua-removechat",
            "lua-setfullchat", "lua-runtime-error", "lua-runtrigger-manual", "lua-low-level-on", "lua-low-level-off",
            "lua-edit-request-listener", "lua-module-trigger", "lua-module-edit-request", "lua-module-edit-request-deselected",
            "trigger-module-deselected", "trigger-command-pipeline", "cbs-triggers", "trigger-module-manual-display",
            "trigger-any-mode-effects"];
        let triggered: Vec<_> = params.iter().filter(|params| matches!(get(params, "observeTriggers", &budget), Some(Value::Bool(true))))
            .map(|params| string(at(params, "id", &budget))).collect();
        // Trigger rows these literal stages cannot reproduce: a `Math.random()` draw the literal CBS does not take, a
        // variable the lore stage writes, a request trigger, which runs at the request this replay does not reach, and
        // the CBS of a trigger prompt or of a module's lorebook.
        let unreplayed = ["trigger-random-cbs-order", "trigger-lore-then-trigger-var", "trigger-decline-request-type", "cbs-triggers",
            "cbs-lorebook"];
        // This literal replay does not supply the application's captured modules or a Lua host. A selected module
        // declines before the start trigger. The deselected module leaves the recorded prompt unchanged.
        let trigger_declines = [("trigger-decline-lua", "trigger-effect-triggerlua"),
            ("trigger-decline-run-llm", "trigger-effect-v2RunLLM"), ("trigger-decline-similarity", "trigger-effect-v2CheckSimilarity"),
            ("trigger-decline-module-trigger", "modules"), ("lua-read-after-cbs-setvar", "trigger-effect-triggerlua"),
            ("lua-read-earlier-trigger-write", "trigger-effect-triggerlua"), ("lua-setchat", "trigger-effect-triggerlua"),
            ("lua-setchatrole", "trigger-effect-triggerlua"), ("lua-cutchat", "trigger-effect-triggerlua"),
            ("lua-addchat", "trigger-effect-triggerlua"), ("lua-insertchat", "trigger-effect-triggerlua"),
            ("lua-removechat", "trigger-effect-triggerlua"), ("lua-setfullchat", "trigger-effect-triggerlua"),
            ("lua-runtime-error", "trigger-effect-triggerlua"), ("lua-runtrigger-manual", "trigger-effect-triggerlua"),
            ("lua-low-level-on", "trigger-effect-triggerlua"), ("lua-low-level-off", "trigger-effect-triggerlua"),
            ("lua-edit-request-listener", "trigger-effect-triggerlua"), ("lua-module-trigger", "modules"),
            ("lua-module-edit-request", "modules"), ("trigger-module-manual-display", "modules"),
            ("trigger-any-mode-effects", "modules")];
        if ollama {
            // These exact cases require the application's CBS, shared entropy and L05 composition; its comparator
            // consumes all fixture rows. This literal-stage replay retains the original cases and decline controls.
            assert_eq!(composed, app_composition);
            assert_eq!(triggered, route_triggers);
            assert_eq!(cases.len(), 57 + app_composition.len() + route_triggers.len());
        } else { assert!(composed.is_empty() && triggered.is_empty()); }
        let mut mismatches = Vec::new();
        let mut declined = 0;
        for (case, params) in cases.iter().zip(params) {
            let id = string(at(case, "id", &budget));
            assert_eq!(string(at(params, "id", &budget)), id);
            if ollama && (composed.contains(&id) || unreplayed.contains(&id.as_str())) { continue; }
            let result = at(case, "result", &budget);
            let replay = replay_case(result, base_root, params, ollama, &budget);
            let mut problems = Vec::new();
            let decline = match triggered.contains(&id) {
                true => trigger_declines.iter().find(|(row, _)| *row == id).map(|(_, name)| (*name).to_owned()),
                false => get(params, "decline", &budget).map(string),
            };
            if let Some(decline) = decline {
                // `start` itself refuses: no host request goes out before the decline.
                declined += 1;
                match PromptMachine::new(replay.input, replay.stages).start(&budget) {
                    Err(StageError::Unsupported(name) | StageError::Invalid(name)) if name == decline => {}
                    other => problems.push(format!("want a decline of {decline:?} at start, got {other:?}")),
                }
                if !problems.is_empty() { mismatches.push(format!("{id}:\n    {}", problems.join("\n    "))); }
                continue;
            }
            let stored = replay.stored_last_memory.clone();
            let stored_state = replay.stored_scriptstate.as_ref().map(|value| copy(value, &budget).unwrap());
            let stored_messages = copy(&replay.stored_messages, &budget).unwrap();
            let history_start = replay.input.history_start.unwrap_or(0);
            let continuing = replay.input.continue_instruction;
            let tape = get(result, "host", &budget).and_then(Value::array).unwrap_or_default();
            let outcome = run(replay, tape, &budget, &mut problems);
            let mut check = |name: &str, want: String, got: String| {
                if want != got { problems.push(format!("{name}: want {want}\n      got  {got}")); }
            };
            let want = |key: &str| stringify(at(result, key, &budget), &budget);
            if !ollama { check("flushError", "null".into(), want("flushError")); }
            let stored_after = |effects: &[Effect], sent: bool, check: &mut dyn FnMut(&str, String, String)| {
                check("lastMemory", want("lastMemory"), last_memory(effects, &stored, &budget));
                if !ollama {
                    check("scriptstate", want("scriptstate"), scriptstate(effects, stored_state.as_ref(), &budget));
                    check("rewritten", want("rewritten"), rewritten(effects, &stored_messages, sent, continuing, history_start, &budget));
                }
            };
            let not_sent = |check: &mut dyn FnMut(&str, String, String)| {
                check("sent", want("sent"), "false".into());
                check(if ollama { "messages" } else { "request" }, want(if ollama { "messages" } else { "request" }), "null".into());
                check("generation", want("generation"), "null".into());
                if !ollama { check("biases", want("biases"), "null".into()); }
            };
            match outcome {
                Ok(PromptOutcome::Ready(output)) => {
                    check("sent", want("sent"), "true".into());
                    if ollama {
                        check("messages", want("messages"), request_view(&output.messages, true, &budget));
                    } else {
                        let request = at(result, "request", &budget);
                        check("prompt_chat", stringify(at(request, "prompt_chat", &budget), &budget), request_view(&output.messages, false, &budget));
                        let tokens = if is_text(get(params, "capture", &budget), "replacer") { "null".into() } else { number(output.max_tokens, &budget) };
                        check("max_tokens", stringify(at(request, "max_tokens", &budget), &budget), tokens);
                        check("biases", want("biases"), biases(&output, &budget));
                    }
                    // The Ollama rows record the counts alone.
                    let parts: Vec<_> = output.token_breakdown.iter()
                        .map(|(source, tokens)| format!("\"{}\":{}", source.name(), number(*tokens, &budget))).collect();
                    let breakdown = if ollama { String::new() } else { format!(",\"tokenBreakdown\":{{{}}}", parts.join(",")) };
                    let generation = format!("{{\"inputTokens\":{},\"outputTokens\":{},\"maxContext\":{}{breakdown}}}",
                        number(output.input_tokens, &budget), number(output.output_tokens, &budget), number(output.max_context, &budget));
                    // Whether the store sorts the keys of what it saves depends on the write, so their order is left out.
                    let sorted = |source: String| serde_json::from_str::<serde_json::Value>(&source).unwrap().to_string();
                    check("generation", sorted(want("generation")), sorted(generation));
                    check("errors", want("errors"), "[]".into());
                    stored_after(&output.effects, true, &mut check);
                }
                Ok(PromptOutcome::Failed { reason: PromptFailure::ContextLimit { required_tokens, recheck }, effects }) => {
                    let prefix = if recheck { "\n\nAt token rechecking. Required Tokens: " } else { "\n\nRequired Tokens: " };
                    let message = format!("{TOO_MUCH_TOKEN}{prefix}{}", number(required_tokens, &budget));
                    check("errors", want("errors"), format!("[{}]", stringify(&units_value(&js::s(&message), &budget), &budget)));
                    not_sent(&mut check);
                    stored_after(&effects, false, &mut check);
                }
                Ok(PromptOutcome::Failed { reason: PromptFailure::StopSending, effects }) => {
                    check("errors", want("errors"), "[]".into());
                    not_sent(&mut check);
                    stored_after(&effects, false, &mut check);
                }
                Ok(PromptOutcome::Failed { reason, .. }) => problems.push(format!("failed with {reason:?}")),
                Err(error) => problems.push(format!("refused with {error:?}")),
            }
            if !problems.is_empty() { mismatches.push(format!("{id}:\n    {}", problems.join("\n    "))); }
        }
        let skipped = if ollama { composed.len() + unreplayed.len() } else { 0 };
        (cases.len() - skipped, declined, mismatches)
    }

    #[test]
    fn prompt_preparation_matches_the_send_oracle() {
        let (cases, declined, mismatches) = replay(SEND_EXPECTED, SEND_CASES, false);
        assert_eq!((cases, declined), (136, 9));
        assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
    }

    #[test]
    fn the_ollama_literal_cases_reproduce_through_the_machine() {
        let (cases, declined, mismatches) = replay(OLLAMA_EXPECTED, OLLAMA_CASES, true);
        assert_eq!((cases, declined), (99, 55));
        assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
    }

    // The first recorded send case, with `edit` applied to its character and conversation.
    fn base_replay(edit: impl FnOnce(&mut Value, &mut Value, &Budget)) -> (Replay, Budget) {
        let budget = budget();
        (replay_base(&parse_json(SEND_EXPECTED, &budget).unwrap(), &budget, edit), budget)
    }
    fn replay_base(expected: &Value, budget: &Budget, edit: impl FnOnce(&mut Value, &mut Value, &Budget)) -> Replay {
        let case = &at(expected, "cases", budget).array().unwrap()[0];
        assert_eq!(string(at(case, "id", budget)), "base-order");
        let result = at(case, "result", budget);
        let base_root = at(at(result, "database", budget), "root", budget);
        let params = parse_json("{\"tokenizer\":\"cl100k_base\"}", budget).unwrap();
        let mut replay = replay_case(result, base_root, &params, false, budget);
        // The base case counts with the plugin tokenizer; one count per text keeps these tests off the host.
        replay.stages.tokens = Box::new(RecordedTokens {
            builtin: None, memo: Some(HashMap::new()),
            accounting: risunest_tokenizer::counter::ChatAccounting { additional_tokens: 3, use_name: true, ..Default::default() }, pending: None,
        });
        edit(&mut replay.input.character, &mut replay.input.conversation, budget);
        replay
    }
    pub(crate) fn text_context() -> (Ctx, Budget) {
        let (replay, budget) = base_replay(|_, _, _| {});
        let shared = Arc::new(Mutex::new(Exchange { budget: Some(budget.clone()), ..Exchange::default() }));
        (Ctx { shared, stages: replay.stages, effects: Vec::new(), committed: false, trigger_started: false, messages: None, history: None, records: Vec::new() }, budget)
    }

    fn set(object: &mut Value, key: &str, json: &str, budget: &Budget) {
        object.define(Text::from_str(key, budget).unwrap(), parse_json(json, budget).unwrap(), budget).unwrap();
    }

    // Drives the machine, answering plugin token counts with one token per text and passing other requests to `reply`.
    fn drive(replay: Replay, budget: &Budget, reply: impl FnMut(HostRequest) -> HostReply) -> Result<PromptOutcome, StageError> {
        drive_machine(&mut PromptMachine::new(replay.input, replay.stages), budget, reply)
    }

    fn drive_machine(machine: &mut PromptMachine, budget: &Budget, mut reply: impl FnMut(HostRequest) -> HostReply) -> Result<PromptOutcome, StageError> {
        drive_waiting(machine, budget, |_, request| reply(request))
    }

    fn drive_waiting(machine: &mut PromptMachine, budget: &Budget, mut reply: impl FnMut(&mut PromptMachine, HostRequest) -> HostReply)
        -> Result<PromptOutcome, StageError> {
        let mut step = machine.start(budget)?;
        loop {
            step = match step {
                Step::Done(outcome) => return Ok(outcome),
                Step::NeedsHost(HostRequest::PluginTokenizer { .. }) => machine.resume(HostReply::Tokens(vec![0.0]), budget)?,
                Step::NeedsHost(request) => { let reply = reply(machine, request); machine.resume(reply, budget)? }
            };
        }
    }
    fn contents(outcome: &PromptOutcome) -> Vec<String> {
        let PromptOutcome::Ready(output) = outcome else { panic!("not ready: {outcome:?}") };
        output.messages.iter().map(|message| format!("{}:{}", role_name(message.role), String::from_utf16(&message.content.units().collect::<Vec<_>>()).unwrap())).collect()
    }

    #[test]
    fn process_injection_updates_later_script_cbs() {
        struct Covered(usize);
        impl MemoryStage for Covered {
            fn summary_boundary(&self) -> Option<usize> { Some(self.0) }
            fn run(&mut self, _: MemoryInput, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { panic!("memory is off") }
            fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { panic!("memory is off") }
        }
        // A saved summary keeps the ordinals of the complete history: four of the six skipped rows are enabled.
        for (start, covered, target, script_index, thinks) in [(Some(6), None, 7, 7, false), (None, None, 1, 0, false), (Some(6), Some(4), 7, 4, true)] {
            let (mut replay, budget) = base_replay(|character, conversation, budget| {
                set(character, "customscript", &format!(r#"[
                    {{"type":"editprocess","in":"WRITE:","out":"STORED:"}},
                    {{"type":"editprocess","in":"STORED:","out":"@@inject"}},
                    {{"type":"editprocess","in":"first","out":"read={{{{previouschatlog::{target}}}}}/{{{{chatindex}}}}"}}
                ]"#), budget);
                set(conversation, "message", r#"[
                    {"role":"user","data":"OLD","chatId":"hidden","disabled":true},
                    {"role":"user","data":"WRITE:first"},
                    {"role":"char","data":"<Thoughts>Earlier.</Thoughts>Reply.","chatId":"two"}
                ]"#, budget);
            });
            set(replay.input.preset.as_mut().unwrap(), "promptSettings", r#"{"maxThoughtTagDepth":5}"#, &budget);
            replay.input.history_start = start;
            if let Some(covered) = covered { replay.stages.memory = Box::new(Covered(covered)); }
            replay.stages.scripts = window_scripts(&replay.input, &budget).1;
            let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
            let messages = contents(&outcome);
            assert!(messages.contains(&format!("user:read=STORED:first/{script_index}")), "{messages:?}");
            let PromptOutcome::Ready(output) = outcome else { unreachable!() };
            let edited: Vec<f64> = output.effects.iter().filter_map(|effect| match effect {
                Effect::Message(MessageEdit::SetId { index, .. } | MessageEdit::SetData { index, .. }) => Some(*index),
                _ => None,
            }).collect();
            assert_eq!(edited, [target as f64; 2]);
            let reply = output.messages.iter().find(|message| message.content.equals_ascii(b"Reply.")).unwrap();
            assert_eq!(reply.thoughts.as_ref().is_some_and(|thoughts| !thoughts.is_empty()), thinks);
        }
    }

    #[test]
    fn repeat_back_reads_injected_data_from_the_previous_row() {
        for start in [None, Some(6)] {
            let (mut replay, budget) = base_replay(|character, conversation, budget| {
                set(character, "customscript", r#"[
                    {"type":"editprocess","in":"WRITE","out":"STORED"},
                    {"type":"editprocess","in":":tag","out":"@@inject"},
                    {"type":"editprocess","in":"STORED|WRITE","out":"@@repeat_back end"}
                ]"#, budget);
                set(conversation, "message", r#"[
                    {"role":"user","data":"WRITE:tag","chatId":"one"},
                    {"role":"user","data":"second:","chatId":"two"}
                ]"#, budget);
            });
            replay.input.history_start = start;
            replay.stages.scripts = window_scripts(&replay.input, &budget).1;
            let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
            let messages = contents(&outcome);
            assert!(messages.contains(&"user:second:STORED".to_string()), "{start:?}: {messages:?}");
        }
    }

    #[test]
    fn a_lua_edit_request_yields_the_final_array_and_takes_the_listener_result() {
        let lua = |character: &mut Value, _: &mut Value, budget: &Budget| {
            set(character, "triggerscript", r#"[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":""}]}]"#, budget);
        };
        let (replay, budget) = base_replay(lua);
        let mut payload = None;
        let outcome = drive(replay, &budget, |request| {
            let HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode: LuaMode::EditRequest, payload: sent, .. } = request else { panic!("{request:?}") };
            payload = Some(stringify(&sent, &crate::machine::tests::budget()));
            HostReply::Value(parse_json(r#"[{"role":"user","content":"Edited."}]"#, &crate::machine::tests::budget()).unwrap())
        }).unwrap();
        let payload = payload.expect("an editRequest yield");
        assert!(payload.starts_with(r#"[{"role":"system","content":"Synthetic main."}"#), "{payload}");
        assert!(payload.contains(r#""memo":"message-b","attr":[],"thoughts":[],"removable":true}"#), "{payload}");
        assert!(payload.contains(r#""memo":"message-c","attr":[],"thoughts":[]}"#), "{payload}");
        assert_eq!(contents(&outcome), vec!["user:Edited."]);
        // A listener that throws leaves the array as it was.
        let (replay, budget) = base_replay(lua);
        let failed = drive(replay, &budget, |_| HostReply::Failed { message: Text::from_str("boom", &crate::machine::tests::budget()).unwrap() }).unwrap();
        let (replay, budget) = base_replay(|_, _, _| {});
        assert_eq!(contents(&failed), contents(&drive(replay, &budget, |request| panic!("{request:?}")).unwrap()));
        // The batch result and writes are independent: throws keep prior writes, and edit listeners ignore stop.
        for result in [r#"[{"role":"user","content":"Lua array."}]"#, "null", "undefined"] {
            let (replay, budget) = base_replay(lua);
            let outcome = drive(replay, &budget, |_| {
                let budget = crate::machine::tests::budget();
                let value = if result == "undefined" { Value::Undefined } else { parse_json(result, &budget).unwrap() };
                let effects = ["first", "second"].into_iter().map(|value| Effect::ChatVariable {
                    name: Text::from_str("lua", &budget).unwrap(), value: Value::Text(Text::from_str(value, &budget).unwrap()),
                }).collect();
                HostReply::Lua(LuaReply { value, effects, stop_sending: true })
            }).unwrap();
            assert_eq!(contents(&outcome), if result.starts_with('[') { vec!["user:Lua array.".to_string()] } else { contents(&failed) });
            let PromptOutcome::Ready(output) = outcome else { unreachable!() };
            assert!(matches!(output.effects.first(), Some(Effect::ChatField { field, .. }) if field.equals_ascii(b"lastMemory")));
            let writes: Vec<_> = output.effects.iter().filter_map(|effect| match effect {
                Effect::ChatVariable { name, value } if name.equals_ascii(b"lua") => Some(string(value)),
                _ => None,
            }).collect();
            assert_eq!(writes, vec!["first", "second"]);
        }
        let (replay, budget) = base_replay(lua);
        let outcome = drive(replay, &budget, |_| HostReply::Unsupported(Cow::Borrowed("lua-host"))).unwrap();
        let PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), effects } = outcome else { panic!("{outcome:?}") };
        assert_eq!(name, "lua-host");
        assert_eq!(changes(&effects), [r#"lastMemory:"NewChat""#]);
    }

    #[test]
    fn prompt_text_keeps_raw_lua_edits_or_the_original_when_a_listener_throws() {
        let original = r#"[{"role":"system","content":"Template."}]"#;
        let edited = r#"[{"role":"assistant","content":"  Stored.  ","extra":{"keep":true},"memo":7}]"#;
        for throws in [false, true] {
            let (mut replay, budget) = base_replay(|character, _, budget| {
                set(character, "triggerscript", r#"[{"type":"manual","effect":[{"type":"triggerlua","code":""}]}]"#, budget);
            });
            set(&mut replay.input.root, "promptInfoInsideChat", "true", &budget);
            set(&mut replay.input.root, "promptTextInfoInsideChat", "true", &budget);
            set(replay.input.preset.as_mut().unwrap(), "promptTemplate",
                r#"[{"type":"plain","role":"system","text":"  Template.  "},{"type":"chat","rangeStart":0,"rangeEnd":"end"}]"#, &budget);
            let outcome = drive(replay, &budget, |request| {
                let HostRequest::Lua { mode: LuaMode::EditRequest, payload, .. } = request else { panic!("{request:?}") };
                if stringify(&payload, &budget) != original {
                    return HostReply::Value(parse_json(r#"[{"role":"user","content":"Wire."}]"#, &budget).unwrap());
                }
                if throws { return HostReply::Failed { message: Text::from_str("boom", &budget).unwrap() }; }
                HostReply::Value(parse_json(edited, &budget).unwrap())
            }).unwrap();
            assert_eq!(contents(&outcome), ["user:Wire."]);
            let PromptOutcome::Ready(output) = outcome else { unreachable!() };
            assert_eq!(stringify(output.prompt_text.as_ref().unwrap(), &budget), if throws { original } else { edited }, "metadata edit result");
        }
    }

    /// Chat variables as `name=value` and chat fields as `field:value`, with each value as `JSON.stringify` writes it.
    fn changes(effects: &[Effect]) -> Vec<String> {
        let budget = budget();
        let name = |text: &Text| String::from_utf16_lossy(&text.units().collect::<Vec<_>>());
        effects.iter().map(|effect| match effect {
            Effect::ChatVariable { name: key, value } => format!("{}={}", name(key), stringify(value, &budget)),
            Effect::ChatField { field, value } => format!("{}:{}", name(field), stringify(value, &budget)),
            Effect::Message(_) => "message".into(),
            _ => "other".into(),
        }).collect()
    }

    #[test]
    fn a_lua_edit_request_carries_the_changes_the_send_made_before_it() {
        // The listeners read the chat through an access to the current chat (`runLuaEditTriggerBatch`,
        // `src/ts/process/scriptings.ts:1903-1909`), which holds what CBS wrote earlier in the send, while the store holds
        // none of it until the send ends.
        let (mut replay, budget) = base_replay(|character, _, budget| {
            set(character, "triggerscript", r#"[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":""}]}]"#, budget);
        });
        let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
        replay.stages.text = Box::new(FirstParseWrites { inner, written: Default::default() });
        let mut sent = None;
        let outcome = drive(replay, &budget, |request| {
            let HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode: LuaMode::EditRequest, view, .. } = request else { panic!("{request:?}") };
            assert!(view.locals.is_empty());
            sent = Some(changes(&view.effects));
            HostReply::Value(Value::Undefined)
        }).unwrap();
        let sent = sent.expect("an editRequest yield");
        assert!(sent.contains(&r#"parsed="1""#.to_string()), "{sent:?}");
        // No change follows the listeners here, so the request held every change of the send, in order.
        let PromptOutcome::Ready(output) = outcome else { panic!("not ready") };
        assert_eq!(sent, changes(&output.effects));
    }

    /// A start trigger with one `triggerlua` effect that keeps its own write until it is done, so its request lists that
    /// write in the view.
    struct LuaStart;
    impl LuaStart {
        fn kept(budget: &Budget) -> Result<Effect, StageError> {
            Ok(Effect::ChatVariable { name: Text::from_str("kept", budget)?, value: Value::Text(Text::from_str("2", budget)?) })
        }
    }
    impl TriggerRunner for LuaStart {
        fn run(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            assert_eq!(request.mode, TriggerMode::Start);
            let text = |value: &str| Text::from_str(value, budget);
            let view = LuaView { effects: vec![Self::kept(budget)?], locals: vec![(text("local")?, Value::Text(text("l")?))] };
            let call = LuaCall { code: text("function onStart() end")?, entry: text("start")?, low_level: true, deadline: LuaDeadline::Listener };
            Ok(Step::NeedsHost(HostRequest::Lua { trigger: LuaTrigger::Effect { trigger: 1, effect: 0, call }, mode: LuaMode::Trigger(TriggerMode::Start),
                payload: Value::Undefined, view }))
        }
        fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            assert!(matches!(&reply, HostReply::Lua(LuaReply { effects, stop_sending: false, .. }) if effects.is_empty()), "{reply:?}");
            let empty = || Text::from_str("", budget);
            Ok(Step::Done(TriggerOutput { system_prompt_start: empty()?, system_prompt_history_end: empty()?, system_prompt_end: empty()?,
                effects: vec![Self::kept(budget)?], tokens: 0, stop_sending: false, send_ai_prompt: false, display: None, temp_vars: None,
                current_trigger_id: None }))
        }
    }

    #[test]
    fn a_trigger_lua_request_lists_the_changes_of_the_send_before_those_of_the_stage() {
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.triggers = Box::new(LuaStart);
        let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
        replay.stages.text = Box::new(FirstParseWrites { inner, written: Default::default() });
        let mut sent = None;
        let outcome = drive(replay, &budget, |request| {
            let HostRequest::Lua { trigger: LuaTrigger::Effect { trigger: 1, effect: 0, call }, mode: LuaMode::Trigger(TriggerMode::Start),
                payload: Value::Undefined, view } = request else { panic!("{request:?}") };
            assert!(call.code.equals_ascii(b"function onStart() end") && call.entry.equals_ascii(b"start") && call.low_level
                && call.deadline == LuaDeadline::Listener, "{call:?}");
            assert!(matches!(view.locals.as_slice(), [(name, Value::Text(value))] if name.equals_ascii(b"local") && value.equals_ascii(b"l")));
            sent = Some(changes(&view.effects));
            HostReply::Lua(LuaReply { value: Value::Undefined, effects: Vec::new(), stop_sending: false })
        }).unwrap();
        let sent = sent.expect("a triggerlua yield");
        assert!(sent.contains(&r#"parsed="1""#.to_string()), "{sent:?}");
        let PromptOutcome::Ready(output) = outcome else { panic!("not ready") };
        let stored = changes(&output.effects);
        let kept = stored.iter().position(|change| change == r#"kept="2""#).expect("the trigger's write");
        assert_eq!(sent, stored[..=kept]);
    }

    /// A memory mode that keeps the last chat and puts a summary before it. A contract stage: the memory modes are not
    /// ported, so the test below checks the machine's side of `MemoryStage`, not recorded TS output.
    struct Summary { error: Option<&'static str> }
    impl MemoryStage for Summary {
        fn run(&mut self, mut input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
            let last = input.chats.pop().ok_or_else(|| invalid("chats"))?;
            let mut summary = PromptMessage::new(Role::System, Text::from_str("Summary.", budget)?);
            summary.memo = Some(Text::from_str("supaMemory", budget)?);
            Ok(Step::Done(MemoryOutput {
                chats: vec![summary, last], current_tokens: input.current_tokens,
                effects: vec![Effect::ChatField { field: Text::from_str("supaMemoryData", budget)?, value: Value::Text(Text::from_str("kept", budget)?) }],
                error: self.error.map(|error| Text::from_str(error, budget)).transpose()?,
            }))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("resume")) }
    }

    #[test]
    fn lua_request_memos_keep_their_scalar_type_where_history_identifies_the_row() {
        for (memory, same_content, typed) in [(false, false, true), (true, false, true), (true, true, false)] {
            let (mut replay, budget) = base_replay(|character, conversation, budget| {
                set(character, "triggerscript",
                    r#"[{"type":"manual","effect":[{"type":"triggerlua","code":"listenEdit('editRequest', function(id, data) return data end)"}]}]"#, budget);
                if memory { set(character, "supaMemory", "true", budget); }
                let first = if same_content { "Redact me." } else { "Earlier." };
                set(conversation, "message", &format!(r#"[
                    {{"role":"user","data":"{first}","chatId":"42"}},
                    {{"role":"user","data":"Redact me.","chatId":42}}
                ]"#), budget);
            });
            if memory {
                set(&mut replay.input.root, "hypav2", "true", &budget);
                replay.stages.memory = Box::new(Summary { error: None });
            }
            let outcome = drive(replay, &budget, |request| {
                let HostRequest::Lua { mode: LuaMode::EditRequest, mut payload, .. } = request else { panic!("{request:?}"); };
                let Value::Array(rows) = &mut payload else { panic!("expected a message array"); };
                let row = rows.as_mut_slice().iter_mut().find(|row| matches!(row.get(b"content", &budget).unwrap(),
                    Some(Value::Text(content)) if content.equals_ascii(b"Redact me."))).unwrap();
                let memo = row.get(b"memo", &budget).unwrap().unwrap();
                if typed {
                    assert!(matches!(memo, Value::Number(value) if *value == 42.0));
                } else {
                    assert!(matches!(memo, Value::Text(text) if text.equals_ascii(b"42")));
                }
                row.define(Text::from_str("content", &budget).unwrap(), Value::Text(Text::from_str("Redacted.", &budget).unwrap()), &budget).unwrap();
                HostReply::Value(payload)
            }).unwrap();
            assert!(contents(&outcome).contains(&"user:Redacted.".to_owned()));
        }
    }

    #[test]
    fn lua_request_memos_do_not_reattach_to_a_rewritten_memory_row() {
        let budget = budget();
        let message = |role, content| {
            let mut row = PromptMessage::new(role, Text::from_str(content, &budget).unwrap());
            row.memo = Some(Text::from_str("42", &budget).unwrap());
            row
        };
        let mut prompt = Prompt::default();
        let original = prompt.add(message(Role::User, "An original turn."));
        let scalar = Value::Number(42.0);
        for row in [message(Role::User, "Rewritten."), message(Role::Assistant, "An original turn.")] {
            let mut raw = OwnedVec::new(&budget).unwrap();
            raw.push((original, &scalar)).unwrap();
            keep_memory_memos(&prompt, &[original], &[row], &mut raw, &budget).unwrap();
            assert_eq!(raw.as_slice().len(), 1, "memory replacement has no proven typed origin");
        }
    }

    #[test]
    fn a_saved_summary_receives_the_greeting_and_the_prompt_position_of_the_first_tail_row() {
        struct Boundary;
        impl MemoryStage for Boundary {
            fn summary_boundary(&self) -> Option<usize> { Some(4100) }
            fn run_with_history(&mut self, input: MemoryInput, _: OwnedVec<(usize, Value)>, start: usize, budget: &Budget)
                -> Result<Step<MemoryOutput>, StageError> {
                assert_eq!(start, 3);
                assert_eq!(input.chats.iter().map(|row| String::from_utf16(&row.content.units().collect::<Vec<_>>()).unwrap()).collect::<Vec<_>>(),
                    ["Example.", "[Start a new chat]", "Greeting.", "Tail."]);
                Summary { error: None }.run(input, budget)
            }
            fn run(&mut self, _: MemoryInput, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { panic!("missing history position") }
            fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { panic!("unexpected resume") }
        }
        let (mut replay, budget) = base_replay(|character, conversation, budget| {
            set(character, "supaMemory", "true", budget);
            set(character, "exampleMessage", r#""<user>: Example.""#, budget);
            set(character, "firstMessage", r#""Greeting.""#, budget);
            set(conversation, "fmIndex", "-1", budget);
            set(conversation, "message", r#"[{"role":"user","data":"Tail.","chatId":"current"}]"#, budget);
        });
        set(&mut replay.input.root, "hypaV3", "true", &budget);
        set(replay.input.preset.as_mut().unwrap(), "promptSettings", "{}", &budget);
        replay.input.history_start = Some(4100);
        replay.stages.memory = Box::new(Boundary);
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        let messages = contents(&outcome);
        assert!(messages.contains(&"system:<Previous Conversation>Summary.</Previous Conversation>".to_string()));
        assert!(messages.contains(&"user:Tail.".to_string()));
    }

    #[test]
    fn a_memory_stage_replaces_trimming_and_its_summary_is_wrapped() {
        let (mut replay, budget) = base_replay(|character, _, budget| set(character, "supaMemory", "true", budget));
        set(&mut replay.input.root, "hypav2", "true", &budget);
        replay.stages.memory = Box::new(Summary { error: None });
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        let PromptOutcome::Ready(output) = &outcome else { panic!("{outcome:?}") };
        assert!(matches!(output.effects.as_slice(), [Effect::ChatField { field, .. }] if field.equals_ascii(b"supaMemoryData")));
        let contents = contents(&outcome);
        assert!(contents.contains(&"system:<Previous Conversation>Summary.</Previous Conversation>".to_string()), "{contents:?}");
        assert!(!contents.iter().any(|content| content.contains("First question")), "{contents:?}");
        assert!(contents.iter().any(|content| content == "user:Second question."), "{contents:?}");
        // The memory updates a failing stage returns are stored with its error.
        let (mut replay, budget) = base_replay(|character, _, budget| set(character, "supaMemory", "true", budget));
        set(&mut replay.input.root, "hypav2", "true", &budget);
        replay.stages.memory = Box::new(Summary { error: Some("Memory failed.") });
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        assert!(matches!(&outcome, PromptOutcome::Failed { reason: PromptFailure::Memory(error), effects: stored }
            if error.equals_ascii(b"Memory failed.")
                && matches!(stored.as_slice(), [Effect::ChatField { field, .. }] if field.equals_ascii(b"supaMemoryData"))), "{outcome:?}");
    }

    // `start` itself refuses, so no host request went out before the decline.
    fn declined_at_start(replay: Replay, budget: &Budget) -> String {
        match PromptMachine::new(replay.input, replay.stages).start(budget) {
            Err(StageError::Unsupported(name) | StageError::Invalid(name)) => name.into_owned(),
            Ok(Step::NeedsHost(request)) => panic!("{request:?} before a decline"),
            other => panic!("{other:?}"),
        }
    }

    fn history_processor(rows: &Value, window_start: Option<usize>, budget: &Budget) -> Box<dyn TextProcessor + Send> {
        use risunest_cbs_experimental::cbs::processor::{Character, Chat, Database, Processor, Snapshot, Source};
        let character = Character { first_message: Some(js::s("Synthetic greeting.")), chat: Chat { window_start, first_message_index: -1.0,
            messages: rows.array().unwrap().iter().map(|row| copy(row, budget).unwrap()).collect(), ..Chat::default()
        }, ..Character::default() };
        let source = Source::Database(Box::new(Database { character: Some(character), ..Database::default() }));
        Box::new(Processor::new(Snapshot { source, ..Snapshot::default() }, risunest_ir::rng::Tape::new(Vec::new())))
    }

    #[test]
    fn prompt_history_assigns_each_id_before_cbs_and_keeps_its_memo() {
        let (mut replay, budget) = base_replay(|_, conversation, budget| {
            set(conversation, "message", r#"[
                {"role":"char","chatId":"","data":"Reset","disabled":"allBefore"},
                {"role":"user","chatId":"","data":"First"},
                {"role":"char","chatId":"","data":"Skipped","disabled":true},
                {"role":"user","chatId":"","data":"Last"}
            ]"#, budget);
        });
        let preset = replay.input.preset.as_mut().unwrap();
        set(preset, "promptTemplate", r#"[{"type":"chat","rangeStart":0,"rangeEnd":"end"}]"#, &budget);
        set(preset, "promptSettings", r#"{"trimStartNewChat":true,"sendName":true}"#, &budget);
        set(preset, "messageNameTemplate", r#""{{history}}""#, &budget);
        replay.stages.text = history_processor(at(&replay.input.conversation, "message", &budget), None, &budget);
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        let PromptOutcome::Ready(output) = outcome else { panic!("{outcome:?}") };
        let [Effect::Message(MessageEdit::SetId { index: 1.0, chat_id: first }),
            Effect::Message(MessageEdit::SetId { index: 3.0, chat_id: last }),
            Effect::ChatField { field, value: Value::Text(memory) }] = output.effects.as_slice() else { panic!("{:?}", output.effects) };
        assert!(field.equals_ascii(b"lastMemory"));
        assert_eq!(memory, first);
        assert_ne!(first, last);
        let [earlier, later] = output.messages.as_slice() else { panic!("{:?}", output.messages) };
        assert_eq!(earlier.memo.as_ref(), Some(first));
        assert_eq!(later.memo.as_ref(), Some(last));
        let history = earlier.content.as_unicode().unwrap();
        assert!(history.contains(first.as_unicode().unwrap()));
        assert!(!history.contains(last.as_unicode().unwrap()));
        assert!(later.content.as_unicode().unwrap().contains(last.as_unicode().unwrap()));
    }

    #[test]
    fn additional_text_uses_the_conversation_head_and_parses_only_selected_information() {
        use risunest_cbs_experimental::cbs::processor::{Character, Chat, Database, Processor, Snapshot, Source};

        // Equal scores keep document order at the embedding boundary.
        struct TiedSearch;
        impl SimilaritySearch for TiedSearch {
            fn search(&mut self, documents: Vec<Text>, query: Text, _: &Budget) -> Result<Step<Vec<Text>>, StageError> {
                assert_eq!(query.as_unicode(), Some("Bound user: One.\n\nName: Two.\n\nGuest: Three.\n\nName: Four."));
                Ok(Step::Done(documents))
            }
            fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<Vec<Text>>, StageError> { Err(invalid("resume")) }
        }

        let (mut replay, budget) = base_replay(|character, conversation, budget| {
            set(character, "name", r#""Name""#, budget);
            set(character, "nickname", r#""Alias""#, budget);
            set(character, "desc", r#""Guide.""#, budget);
            set(character, "additionalText", r#""A.\n\n\n\n{{getvar::number}}.\n\nD.""#, budget);
            set(character, "personality", r#""Kind.""#, budget);
            set(conversation, "bindedPersona", r#""persona-b""#, budget);
            set(conversation, "message", r#"[
                {"role":"user","data":"One.","chatId":"a"},
                {"role":"char","data":"Two.","disabled":"allBefore","chatId":"b"},
                {"role":"user","saying":"Guest","data":"{{setvar::number::Three}}Three.","chatId":"c"},
                {"role":"char","data":"Four.","chatId":"d"},
                {"role":"user","data":"Five.","chatId":"e"}]"#, budget);
        });
        replay.input.history_start = Some(2);
        replay.stages.additional = Some(Box::new(TiedSearch));
        let stored = at(&replay.input.conversation, "message", &budget);
        let character = Character { name: js::s("Name"), nickname: js::s("Alias"),
            chat: Chat { window_start: replay.input.history_start,
                messages: stored.array().unwrap().iter().map(|row| copy(row, &budget).unwrap()).collect(), ..Chat::default()
            }, ..Character::default() };
        let source = Source::Database(Box::new(Database { character: Some(character), ..Database::default() }));
        replay.stages.text = Box::new(Processor::new(Snapshot { source, ..Snapshot::default() }, risunest_ir::rng::Tape::new(Vec::new())));
        replay.stages.triggers = start_triggers(&replay.input, &budget);
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        let sent = contents(&outcome).join("\n");
        assert!(sent.contains("Guide.\n\nA.\n\n\n\nThree.\n\nDescription of Alias: Kind."), "selected information: {sent}");
    }

    #[test]
    fn presend_history_uses_live_complete_rows_a_window_snapshot_and_updated_lore() {
        use risunest_lorebook::selector::{LoreInput, LoreSelection};
        for (history_start, paged) in [(None, false), (Some(0), false), (Some(8), false), (None, true), (Some(8), true)] {
            let (mut replay, budget) = base_replay(|character, conversation, budget| {
                set(character, "loreSettings", r#"{"scanDepth":1,"recursiveScanning":false}"#, budget);
                set(character, "globalLore", r#"[
                    {"id":"matched","key":"latest last","content":"Matched the rewritten row.","insertorder":100},
                    {"id":"forced","key":"absent","content":"@@keep_activate_after_match\nRead the new variable.","insertorder":100}]"#, budget);
                set(conversation, "message", &format!(r#"[
                    {{"role":"user","data":"{{{{setvar::mood::first}}}}First.","chatId":"a"}},
                    {{"role":"char","data":"Saw {{{{previouschatlog::{}}}}}/{{{{getvar::mood}}}}/{{{{role}}}}.{{{{setvar::mood::last}}}}","chatId":"b"}},
                    {{"role":"user","data":"Latest {{{{getvar::mood}}}}.{{{{setvar::__internal_ka_forced::true}}}}","chatId":"c"}}]"#,
                    history_start.unwrap_or_default()), budget);
            });
            replay.input.history_start = history_start;
            let mut lore = LoreInput::from_records(&replay.input.root, &replay.input.character, &replay.input.conversation, &budget).unwrap();
            lore.history_start = history_start.unwrap_or_default();
            replay.stages.lore = Box::new(LoreSelection::new(lore, Passthrough, lore_counter(risunest_tokenizer::id::TokenizerId::Cl100kBase),
                risunest_regex::engine::JsPatternEngine::default(), risunest_ir::rng::Tape::new(Vec::new())));
            let stored = at(&replay.input.conversation, "message", &budget);
            replay.stages.text = history_processor(stored, history_start, &budget);
            let stored = copy(stored, &budget).unwrap();
            if paged {
                replay.input.history = Some(risunest_records::history::stored(copy(&stored, &budget).unwrap(), history_start.unwrap_or_default()));
                set(&mut replay.input.conversation, "message", "[]", &budget);
            }
            let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
            let sent = contents(&outcome).join("\n");
            assert!(sent.contains("user:Latest last."), "{sent}");
            assert!(sent.contains("Matched the rewritten row."), "{sent}");
            assert!(sent.contains("Read the new variable."), "{sent}");
            let PromptOutcome::Ready(output) = outcome else { unreachable!() };
            let observed = if history_start.is_some() { "{{setvar::mood::first}}First." } else { "First." };
            assert_eq!(rewritten(&output.effects, &stored, false, false, history_start.unwrap_or_default(), &budget),
                format!(r#"["First.","Saw {observed}/first/null.","Latest last."]"#));
        }
    }

    /// Prepared rows kept in memory.
    #[derive(Debug, Default)]
    struct Rows(Vec<(PromptMessage, Option<Value>, Option<u32>)>);
    impl PreparedWriter for Rows {
        fn append(&mut self, row: PromptMessage, raw: Option<Value>, first_count: Option<u32>, _: &Budget) -> Result<(), StageError> {
            self.0.push((row, raw, first_count));
            Ok(())
        }
        fn finish(self: Box<Self>, _: &Budget) -> Result<Arc<dyn PreparedHistory>, StageError> { Ok(Arc::new(*self)) }
    }
    impl PreparedHistory for Rows {
        fn len(&self) -> usize { self.0.len() }
        fn meta(&self, at: usize, b: &Budget) -> Result<PreparedMeta, StageError> {
            let (row, raw, first_count) = &self.0[at];
            Ok(PreparedMeta { role: row.role, memo: copy_text(&row.memo, b)?, raw_memo: raw.as_ref().map(|raw| copy(raw, b)).transpose()?,
                first_count: *first_count })
        }
        fn row(&self, at: usize, b: &Budget) -> Result<PromptMessage, StageError> { clone_message(&self.0[at].0, b) }
    }

    /// Stored rows, three to a page, with what an index of the pages knows. Collects the rows whose text is read.
    #[derive(Debug)]
    struct Indexed { rows: HistoryRef, read: Arc<Mutex<Vec<usize>>> }
    impl HistorySource for Indexed {
        fn len(&self) -> usize { self.rows.len() }
        fn read(&self, at: usize, projection: Projection, b: &Budget) -> Result<Value, StageError> {
            if projection != Projection::Field("disabled") { self.read.lock().unwrap().push(at); }
            self.rows.read(at, projection, b)
        }
        fn span(&self, range: std::ops::Range<usize>, b: &Budget) -> Result<HistorySpan, StageError> {
            let mut span = HistorySpan { end: range.start, enabled: 0, last_reset: None, parse_identity: true, plain_body: true };
            while span.end < range.end && (span.end == range.start || span.end % 3 != 0) {
                let row = HistorySpan::single(span.end, &self.rows.read(span.end, Projection::Field("disabled"), b)?);
                let data = string(&self.rows.read(span.end, Projection::Field("data"), b)?);
                let id = self.rows.read(span.end, Projection::Field("chatId"), b)?;
                let identity = matches!(id, Value::Text(id) if id.len_units() != 0) && !data.contains("{{");
                if row.last_reset.is_some() { (span.last_reset, span.enabled) = (row.last_reset, 0); }
                span.enabled += row.enabled;
                span.parse_identity &= identity;
                span.plain_body &= row.enabled == 0 || (identity && !data.contains('<') && !data.contains("}}"));
                span.end = row.end;
            }
            Ok(span)
        }
    }

    /// One token for each character and three for each message.
    struct Characters;
    impl TokenCounter for Characters {
        fn count(&mut self, input: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> {
            Ok(Step::Done(match input {
                TokenInput::Text(text) => text.len_units() as u32,
                TokenInput::Message(message) => message.content.len_units() as u32 + 3,
                _ => return Err(invalid("token input")),
            }))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> { Err(invalid("resume")) }
    }

    /// A start trigger that makes these changes, after a wait if it `waits`.
    struct Changes { effects: Vec<Effect>, waits: bool }
    impl TriggerRunner for Changes {
        fn run(&mut self, _: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            if self.waits { Ok(Step::NeedsHost(HostRequest::Wait { milliseconds: 1 })) } else { self.resume(HostReply::Cancelled, budget) }
        }
        fn resume(&mut self, _: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            let empty = || Text::from_str("", budget);
            Ok(Step::Done(TriggerOutput { system_prompt_start: empty()?, system_prompt_history_end: empty()?, system_prompt_end: empty()?,
                effects: std::mem::take(&mut self.effects), tokens: 2, stop_sending: false, send_ai_prompt: false, display: None, temp_vars: None,
                current_trigger_id: None }))
        }
    }

    /// A memory whose summary covers the messages up to the one with the ID `c`, and that stores the tokens left. `rest`
    /// is the stored row after that message.
    struct Covering { rest: Option<usize>, asked: Arc<AtomicBool>, selected: bool }
    impl Covering {
        fn keep_rest(&self, mut chats: Vec<PromptMessage>, mut tokens: f64, start: usize, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
            let covered = if self.selected { start } else {
                chats.iter().position(|row| row.memo.as_ref().is_some_and(|memo| memo.equals_ascii(b"c"))).map_or(0, |at| at + 1)
            };
            for row in chats.drain(..covered) { tokens -= row.content.len_units() as f64 + 3.0; }
            let mut summary = PromptMessage::new(Role::System, Text::from_str("Summary.", budget)?);
            summary.memo = Some(Text::from_str("supaMemory", budget)?);
            chats.insert(0, summary);
            Ok(Step::Done(MemoryOutput { chats, current_tokens: tokens, error: None,
                effects: vec![Effect::ChatField { field: Text::from_str("hypaV3Data", budget)?, value: Value::Number(tokens) }] }))
        }
    }
    impl MemoryStage for Covering {
        fn select_paged_boundary(&mut self, _: &Budget) -> Result<Option<usize>, StageError> {
            self.asked.store(true, std::sync::atomic::Ordering::SeqCst);
            self.selected = self.rest.is_some();
            Ok(self.rest)
        }
        fn run_with_history(&mut self, input: MemoryInput, _: OwnedVec<(usize, Value)>, start: usize, budget: &Budget)
            -> Result<Step<MemoryOutput>, StageError> {
            self.keep_rest(input.chats, input.current_tokens, start, budget)
        }
        fn run_paged(&mut self, source: Arc<dyn PreparedHistory>, tokens: f64, _: f64, start: usize, budget: &Budget)
            -> Result<Step<MemoryOutput>, StageError> {
            self.keep_rest((0..source.len()).map(|at| source.row(at, budget)).collect::<Result<_, _>>()?, tokens, start, budget)
        }
        fn run(&mut self, _: MemoryInput, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("run")) }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("resume")) }
    }

    /// Everything a send leaves: its request, the numbers beside it and its changes in order.
    fn left_by(outcome: Result<PromptOutcome, StageError>, budget: &Budget) -> String {
        let told = |effects: &[Effect]| effects.iter().map(|effect| match effect {
            Effect::Message(MessageEdit::SetId { index, chat_id }) => format!("id {index}={}", string(&Value::Text(chat_id.copy(budget).unwrap()))),
            Effect::Message(MessageEdit::SetData { index, data }) => format!("data {index}={}", stringify(data, budget)),
            Effect::Message(MessageEdit::Append { data, .. }) => format!("append {}", stringify(data, budget)),
            Effect::Message(MessageEdit::Remove { index }) => format!("remove {index}"),
            other => changes(std::slice::from_ref(other)).remove(0),
        }).collect::<Vec<_>>();
        let mut left = match outcome {
            Ok(PromptOutcome::Ready(output)) => format!("{} {} {} {:?} {:?}", request_view(&output.messages, false, budget), output.input_tokens,
                output.output_tokens, output.token_breakdown, told(&output.effects)),
            Ok(PromptOutcome::Failed { reason, effects }) => format!("{reason:?} {:?}", told(&effects)),
            Err(error) => format!("{error:?}"),
        };
        // A row without an ID gets a random one.
        while let Some(at) = (0..left.len().saturating_sub(35)).find(|&at| left.is_char_boundary(at) && left.get(at..at + 36).is_some_and(|id|
            id.bytes().enumerate().all(|(i, byte)| if matches!(i, 8 | 13 | 18 | 23) { byte == b'-' } else { byte.is_ascii_hexdigit() }))) {
            let id = left[at..at + 36].to_owned();
            left = left.replace(&id, "random-id");
        }
        left
    }

    #[test]
    fn a_paged_history_leaves_what_the_complete_one_leaves() {
        let budget = budget();
        let expected = parse_json(SEND_EXPECTED, &budget).unwrap();
        let recent = r#"{"role":"user","data":"Fourth, and this one is far longer than any of the other rows, so that the rest fits with the greeting.","chatId":"d"},
            {"role":"char","data":"Fifth.","chatId":"e"},{"role":"user","data":"Sixth row.","chatId":"f"},
            {"role":"char","data":"<Thoughts>Kept.</Thoughts>Seventh.","chatId":"g"},{"role":"user","data":"Eighth is last.","chatId":"h"}"#;
        let nothing: fn(&Budget) -> Vec<Effect> = |_| Vec::new();
        // The old rows, the scripts, what the start trigger changes, and whether a summary may leave out rows.
        let cases = [
            ("plain rows", r#"{"role":"user","data":"First.","chatId":"a"},{"role":"char","data":"Second row.","chatId":"b"},
                {"role":"user","data":"Third.","chatId":"c"},"#, "[]", nothing, true),
            ("macros that change old rows", r#"{"role":"user","data":"First.{{setvar::mood::calm}}","chatId":"a"},
                {"role":"char","data":"Mood {{getvar::mood}}, {{role}}.","chatId":"b"},{"role":"user","data":"Third.","chatId":"c"},"#, "[]", nothing, false),
            ("tags, inlays and unknown macros", r#"{"role":"user","data":"First {{inlay::picture}}.","chatId":"a"},
                {"role":"char","data":"<Thoughts>Old.</Thoughts>Second.","chatId":"b"},{"role":"user","data":"Third {{unknown::x}}.","chatId":"c"},
                {"role":"char","data":"<Thoughts>Cut.</Thoughts>Extra.","chatId":"c1"},"#, "[]", nothing, true),
            ("disabled rows and other IDs", r#"{"role":"user","data":"Off.","chatId":"a","disabled":true},{"role":"char","data":"No ID."},
                {"role":"user","data":"Third.","chatId":"c"},{"role":"char","data":"Off too.","chatId":"o","disabled":true},
                {"role":"char","data":"Number.","chatId":42},{"role":"user","data":"Empty ID.","chatId":""},"#, "[]", nothing, true),
            ("a reset", r#"{"role":"user","data":"First.","chatId":"a"},{"role":"char","data":"Second row.","chatId":"b"},
                {"role":"user","data":"Third.","chatId":"c"},{"role":"char","data":"Reset.","chatId":"r","disabled":"allBefore"},"#, "[]", nothing, false),
            ("changes of the start trigger", r#"{"role":"user","data":"First.","chatId":"a"},{"role":"char","data":"Second row.","chatId":"b"},
                {"role":"user","data":"Third.","chatId":"c"},"#, "[]", |b| vec![
                    Effect::Message(MessageEdit::Remove { index: 2.0 }),
                    Effect::Message(MessageEdit::SetData { index: 0.0, data: Value::Text(Text::from_str("Changed {{role}}.", b).unwrap()) }),
                    Effect::Message(MessageEdit::Append { role: risunest_ir::chat::MessageRole::Char, data: Value::Text(Text::from_str("Added.", b).unwrap()),
                        chat_id: Text::from_str("added", b).unwrap() }),
                ], false),
            ("a variable of the start trigger", r#"{"role":"user","data":"First.","chatId":"a"},{"role":"char","data":"Second row.","chatId":"b"},
                {"role":"user","data":"Third.","chatId":"c"},"#, "[]", |b| vec![
                    Effect::ChatVariable { name: Text::from_str("mood", b).unwrap(), value: Value::Text(Text::from_str("calm", b).unwrap()) }], true),
            ("scripts", r#"{"role":"user","data":"Off.","chatId":"o","disabled":true},{"role":"user","data":"First.","chatId":"a"},
                {"role":"char","data":"Second row.","chatId":"b"},
                {"role":"user","data":"Third.","chatId":"c"},"#, r#"[{"type":"editprocess","in":"Third.","out":"@@repeat_back end"},
                {"type":"editprocess","in":"First","out":"{{setvar::seen::{{chatindex}}}}First"}]"#, nothing, false),
        ];
        for (name, old, scripts, edits, may_skip) in cases {
            let rows = format!("[{old}{recent}]");
            // `paged` is the source of the paged route: the bare rows, or the rows with an index. A send that `waited` began
            // with the rows from there, and reads that source once its start trigger has waited.
            let send = |max_context: usize, memory: bool, paged: Option<bool>, waited: Option<usize>| {
                let b = &budget;
                let mut replay = replay_base(&expected, b, |character, conversation, b| {
                    set(character, "customscript", scripts, b);
                    set(character, "exampleMessage", r#""<user>: Example.""#, b);
                    if memory { set(character, "supaMemory", "true", b); }
                    set(conversation, "message", &rows, b);
                });
                set(&mut replay.input.root, "hypaV3", "true", b);
                let preset = replay.input.preset.as_mut().unwrap();
                set(preset, "promptSettings", r#"{"maxThoughtTagDepth":12}"#, b);
                set(preset, "maxContext", &max_context.to_string(), b);
                let stored = copy(at(&replay.input.conversation, "message", b), b).unwrap();
                replay.input.history_start = waited;
                if let Some(start) = waited {
                    let rows = stored.array().unwrap()[start..].iter().map(|row| stringify(row, b)).collect::<Vec<_>>().join(",");
                    set(&mut replay.input.conversation, "message", &format!("[{rows}]"), b);
                }
                let (text, runner) = window_scripts(&replay.input, b);
                (replay.stages.text, replay.stages.scripts) = (Box::new(text), runner);
                (replay.stages.tokens, replay.stages.triggers) = (Box::new(Characters), Box::new(Changes { effects: edits(b), waits: waited.is_some() }));
                let rest = stored.array().unwrap().iter().position(|row| is_text(get(row, "chatId", b), "c")).map(|at| at + 1);
                let (asked, read) = (Arc::new(AtomicBool::new(false)), Arc::<Mutex<Vec<usize>>>::default());
                replay.stages.memory = Box::new(Covering { rest, asked: asked.clone(), selected: false });
                let mut source = paged.map(|indexed| {
                    let rows = risunest_records::history::stored(stored, 0);
                    if indexed { Arc::new(Indexed { rows, read: read.clone() }) as HistoryRef } else { rows }
                });
                if paged.is_some() && waited.is_none() {
                    replay.input.history = source.take();
                    set(&mut replay.input.conversation, "message", "[]", b);
                }
                let mut machine = PromptMachine::new(replay.input, replay.stages);
                if paged.is_some() { machine = machine.with_prepared_history(Box::<Rows>::default(), true, scripts == "[]"); }
                if waited.is_some() { machine = machine.with_automatic_window(); }
                let mut requests = Vec::new();
                let outcome = drive_waiting(&mut machine, b, |machine, request| {
                    if let HostRequest::Wait { .. } = request {
                        machine.observe(false, vec![Effect::ObservedHistory { source: source.take().unwrap() }]);
                        return HostReply::Value(Value::Undefined);
                    }
                    let HostRequest::Inlay(InlayRead::Inlay { id }) = request else { panic!("{request:?}") };
                    requests.push(string(&Value::Text(id)));
                    HostReply::Inlay(InlayAnswer::Missing)
                });
                let first = read.lock().unwrap().iter().min().copied();
                ((left_by(outcome, b), requests), asked.load(std::sync::atomic::Ordering::SeqCst), first)
            };
            let mut lengths = std::collections::BTreeSet::new();
            for max_context in (150..620).step_by(10) {
                let (complete, ..) = send(max_context, false, None, None);
                lengths.insert(complete.0.matches("\"role\"").count());
                assert_eq!(send(max_context, false, Some(false), None).0, complete, "{name}, {max_context}");
                for waited in [None, Some(3)].into_iter().take(if matches!(name, "plain rows" | "scripts") { 2 } else { 1 }) {
                    let (indexed, _, first) = send(max_context, false, Some(true), waited);
                    assert_eq!(indexed, complete, "{name}, {max_context}, indexed, {waited:?}");
                    if name == "plain rows" && !complete.0.contains("Third.") { assert!(first > Some(0), "{max_context}, {waited:?}"); }
                }
            }
            // From no message that fits up to every one.
            assert!(lengths.len() > 5 && lengths.first() == Some(&0), "{name}: {lengths:?}");
            let (complete, ..) = send(4000, true, None, None);
            assert!(complete.0.contains("Summary."), "{name}: {complete:?}");
            for indexed in [false, true] {
                let (paged, asked, first) = send(4000, true, Some(indexed), None);
                assert_eq!(paged, complete, "{name}, memory, indexed {indexed}");
                assert_eq!(asked, may_skip, "{name}");
                if name == "plain rows" && indexed { assert_eq!(first, Some(3)); }
            }
        }
    }

    #[test]
    fn an_explicit_window_outlives_a_wait_that_reads_a_shorter_chat() {
        // The window starts at the third message. Others leave this many of the messages while the start trigger waits, and
        // the trigger adds one after it.
        let sent = |left: usize, automatic: bool| {
            let (mut replay, budget) = base_replay(|character, conversation, budget| {
                set(character, "firstMessage", r#""Greeting.""#, budget);
                set(conversation, "fmIndex", "-1", budget);
                set(conversation, "message", "[]", budget);
            });
            let rows = |rows: &str, floor| risunest_records::history::stored(parse_json(rows, &budget).unwrap(), floor);
            replay.input.history_start = Some(2);
            replay.input.history = (!automatic).then(|| rows(r#"[{"role":"user","data":"Third.","chatId":"c"}]"#, 2));
            let (text, runner) = window_scripts(&replay.input, &budget);
            (replay.stages.text, replay.stages.scripts) = (Box::new(text), runner);
            let added = MessageEdit::Append { role: risunest_ir::chat::MessageRole::User, data: Value::Text(Text::from_str("Added.", &budget).unwrap()),
                chat_id: Text::from_str("added", &budget).unwrap() };
            replay.stages.triggers = Box::new(Changes { effects: vec![Effect::Message(added)], waits: true });
            let mut machine = PromptMachine::new(replay.input, replay.stages);
            if automatic { machine = machine.with_automatic_window(); }
            let outcome = drive_waiting(&mut machine, &budget, |machine, request| {
                assert!(matches!(request, HostRequest::Wait { .. }), "{request:?}");
                machine.observe(false, vec![Effect::ObservedHistory { source: rows("[]", if automatic { 0 } else { left }) }]);
                HostReply::Value(Value::Undefined)
            }).unwrap();
            contents(&outcome).into_iter().filter(|row| matches!(row.split_once(':'), Some((_, "Greeting." | "Third." | "Added.")))).collect::<Vec<_>>()
        };
        for left in [2, 1, 0] { assert_eq!(sent(left, false), ["user:Added."], "{left}"); }
        assert_eq!(sent(0, true), ["assistant:Greeting.", "user:Added."]);
    }

    struct UnreachedLore;
    impl LoreSelector for UnreachedLore {
        fn select(&mut self, _: &Budget) -> Result<Step<LoreOutput>, StageError> { panic!("selector before admission") }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<LoreOutput>, StageError> { panic!("selector before admission") }
    }

    const LORE_LEAD: &str = r#"{"key":"","content":"@@keep_activate_after_match\nLead.","alwaysActive":true,"insertorder":100,"comment":"Lead","id":"lead"}"#;
    const LORE_SECOND: &str = r#"{"key":"","content":"@@keep_activate_after_match\nSecond.","alwaysActive":true,"insertorder":100,"comment":"Second","id":"second"}"#;
    const LORE_MALFORMED: &str = r#"{"key":"","content":"@@position\nBroken.","alwaysActive":true,"insertorder":100}"#;

    fn lore_counter(id: risunest_tokenizer::id::TokenizerId) -> risunest_tokenizer::counter::Counter {
        risunest_tokenizer::counter::Counter::new(id, risunest_tokenizer::counter::ChatAccounting::default())
    }

    fn real_lore_replay(entries: &str, counter: risunest_tokenizer::counter::Counter) -> (Replay, Budget) {
        let (mut replay, budget) = base_replay(|_, _, _| {});
        let root = parse_json(r#"{"username":"User","loreBookDepth":10,"loreBookToken":1000}"#, &budget).unwrap();
        let character = parse_json(&format!(r#"{{"name":"Character","globalLore":[{entries}],"loreSettings":{{"recursiveScanning":false}}}}"#), &budget).unwrap();
        let conversation = parse_json(r#"{"message":[]}"#, &budget).unwrap();
        let input = risunest_lorebook::selector::LoreInput::from_records(&root, &character, &conversation, &budget).unwrap();
        replay.stages.lore = Box::new(risunest_lorebook::selector::LoreSelection::new(input, Passthrough, counter,
            risunest_regex::engine::JsPatternEngine::default(), risunest_ir::rng::Tape::new(Vec::new())));
        (replay, budget)
    }

    fn real_lore_machine(entries: &str, counter: risunest_tokenizer::counter::Counter) -> (PromptMachine, Budget) {
        let (replay, budget) = real_lore_replay(entries, counter);
        (PromptMachine::new(replay.input, replay.stages), budget)
    }

    fn assert_lore_prefix(effects: &[Effect], expected: &[&str]) {
        let writes: Vec<_> = effects.iter().map(|effect| match effect {
            Effect::ChatVariable { name, value } => {
                assert!(matches!(value, Value::Text(text) if text.equals_ascii(b"true")));
                String::from_utf16_lossy(&name.units().collect::<Vec<_>>())
            }
            other => panic!("unexpected effect {other:?}"),
        }).collect();
        assert_eq!(writes, expected);
    }

    #[test]
    fn real_lore_select_failure_retains_only_the_completed_prefix_once() {
        let (mut machine, budget) = real_lore_machine(&format!("{LORE_LEAD},{LORE_MALFORMED}"),
            lore_counter(risunest_tokenizer::id::TokenizerId::Cl100kBase));
        assert_eq!(machine.start(&budget).unwrap_err(), invalid("lore-position-argument"));
        assert_lore_prefix(&machine.take_effects(), &["__internal_ka_lead"]);
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn real_lore_resume_failure_keeps_the_original_host_error_and_prefix() {
        let (mut machine, budget) = real_lore_machine(&format!("{LORE_LEAD},{LORE_SECOND}"),
            lore_counter(risunest_tokenizer::id::TokenizerId::Plugin));
        assert!(matches!(machine.start(&budget).unwrap(), Step::NeedsHost(HostRequest::PluginTokenizer { .. })));
        assert!(machine.take_effects().is_empty());
        assert!(matches!(machine.resume(HostReply::Tokens(vec![0.0; 2]), &budget).unwrap(),
            Step::NeedsHost(HostRequest::PluginTokenizer { .. })));
        assert!(machine.take_effects().is_empty());
        let message = Text::from_str("Synthetic tokenizer failure.", &budget).unwrap();
        let expected = StageError::Host(message.units().collect());
        assert_eq!(machine.resume(HostReply::Failed { message }, &budget).unwrap_err(), expected);
        assert_lore_prefix(&machine.take_effects(), &["__internal_ka_lead"]);
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn real_lore_plugin_refusal_discards_the_prefix_for_fallback() {
        let (mut machine, budget) = real_lore_machine(&format!("{LORE_LEAD},{LORE_SECOND}"),
            lore_counter(risunest_tokenizer::id::TokenizerId::Plugin));
        assert!(matches!(machine.start(&budget).unwrap(), Step::NeedsHost(HostRequest::PluginTokenizer { .. })));
        assert!(matches!(machine.resume(HostReply::Tokens(vec![0.0; 2]), &budget).unwrap(), Step::NeedsHost(_)));
        assert_eq!(machine.resume(HostReply::Unsupported(Cow::Borrowed("synthetic-tokenizer")), &budget).unwrap_err(),
            unsupported("synthetic-tokenizer"));
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn real_lore_committing_counter_refusal_is_invalid_with_the_completed_prefix() {
        let gemma = risunest_tokenizer::id::TokenizerId::Gemma;
        let path = gemma.artifact().unwrap().path;
        let bytes = std::fs::read(format!("{}/../../../public{path}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        risunest_tokenizer::id::model::register(gemma, &bytes).unwrap();
        let budget = budget();
        let counter = lore_counter(risunest_tokenizer::id::TokenizerId::GoogleCloud)
            .with_google_cloud(risunest_tokenizer::counter::google::GoogleCloud {
                internal_id: Text::from_str("synthetic-model", &budget).unwrap(),
                access_token: None, memo: Default::default(),
            });
        let (mut machine, budget) = real_lore_machine(&format!("{LORE_LEAD},{LORE_SECOND}"), counter);
        assert!(matches!(machine.start(&budget).unwrap(), Step::NeedsHost(HostRequest::Http(_))));
        assert!(machine.take_effects().is_empty());
        assert!(matches!(machine.resume(HostReply::Http { status: 200, body: br#"{"totalTokens":2}"#.to_vec() }, &budget).unwrap(),
            Step::NeedsHost(HostRequest::Http(_))));
        assert!(machine.take_effects().is_empty());
        assert_eq!(machine.resume(HostReply::Unsupported(Cow::Borrowed("synthetic-http")), &budget).unwrap_err(),
            invalid("synthetic-http"));
        assert_lore_prefix(&machine.take_effects(), &["__internal_ka_lead"]);
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn real_lore_success_places_text_and_transfers_effects_once() {
        let (mut machine, budget) = real_lore_machine(LORE_LEAD,
            lore_counter(risunest_tokenizer::id::TokenizerId::Cl100kBase));
        let mut step = machine.start(&budget).unwrap();
        while let Step::NeedsHost(HostRequest::PluginTokenizer { .. }) = step {
            step = machine.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap();
        }
        let Step::Done(outcome @ PromptOutcome::Ready(_)) = step else { panic!("{step:?}") };
        assert!(contents(&outcome).contains(&"system:Lead.".to_string()), "{outcome:?}");
        let PromptOutcome::Ready(output) = outcome else { unreachable!() };
        let variables: Vec<_> = output.effects.into_iter().filter(|effect| matches!(effect, Effect::ChatVariable { .. })).collect();
        assert_lore_prefix(&variables, &["__internal_ka_lead"]);
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn owned_late_unsupported_keeps_real_lore_effects_without_a_committing_host() {
        for policy in [PromptPolicy::FallbackAllowed, PromptPolicy::Owned] {
            let (mut replay, budget) = real_lore_replay(LORE_LEAD,
                lore_counter(risunest_tokenizer::id::TokenizerId::Cl100kBase));
            replay.stages.triggers = Box::new(DeclinedWhileRunning);
            let mut machine = PromptMachine::with_policy(replay.input, replay.stages, policy);
            let mut step = machine.start(&budget);
            while let Ok(Step::NeedsHost(HostRequest::PluginTokenizer { .. })) = step {
                step = machine.resume(HostReply::Tokens(vec![0.0]), &budget);
            }
            match policy {
                PromptPolicy::FallbackAllowed => assert!(matches!(step, Err(StageError::Unsupported(name)) if name == "trigger-early-return")),
                PromptPolicy::Owned => {
                    let Ok(Step::Done(PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), effects })) = step else { panic!("{step:?}") };
                    assert_eq!(name, "trigger-early-return");
                    assert_lore_prefix(&effects, &["__internal_ka_lead"]);
                }
            }
            assert!(machine.take_effects().is_empty());
            assert!(machine.take_effects().is_empty());
        }
    }

    #[test]
    fn depth_placement_uses_current_chat_length_and_js_splice_bounds() {
        let (replay, budget) = base_replay(|_, _, _| {});
        let shared = Arc::new(Mutex::new(Exchange { budget: Some(budget.clone()), ..Exchange::default() }));
        let mut ctx = Ctx { shared, stages: replay.stages, effects: Vec::new(), committed: false, trigger_started: false, messages: None, history: None, records: Vec::new() };
        let fragment = |position, depth, role, content| risunest_ir::stage::LoreFragment {
            position: Text::from_str(position, &budget).unwrap(), prompt: Text::from_str(content, &budget).unwrap(),
            role, depth, order: 0.0, priority: 0.0, tokens: 0, source: Text::from_str("synthetic", &budget).unwrap(), inject: None,
        };
        let mut prompt = Prompt::default();
        for content in ["A", "B", "C"] {
            let index = prompt.add(message(Role::User, &js::s(content), &budget).unwrap());
            prompt.groups.chats.push(index);
        }
        let lore = Placement::new(vec![
            fragment("depth", -1.0, Role::System, "excluded negative"),
            fragment("depth", f64::NAN, Role::System, "excluded NaN"),
            fragment("depth", 1.9, Role::Assistant, "D"),
            fragment("reverse_depth", 1.5, Role::System, "R"),
            fragment("reverse_depth", -2.0, Role::User, "N"),
            fragment("reverse_depth", 9.0, Role::System, "O"),
            fragment("reverse_depth", f64::INFINITY, Role::User, "I"),
            fragment("reverse_depth", f64::NAN, Role::Assistant, "Q"),
            fragment("depth", f64::INFINITY, Role::User, "Z"),
            fragment("reverse_depth", 0.0, Role::Assistant, "E"),
        ]);
        lore.insert_depth(&mut ctx, &mut prompt).unwrap();
        let contents: Vec<_> = prompt.groups.chats.iter().map(|index| {
            let entry = &prompt.arena[*index];
            (entry.role, String::from_utf16_lossy(&entry.content.units().collect::<Vec<_>>()))
        }).collect();
        assert_eq!(contents, vec![(Role::Assistant, "Q".into()), (Role::User, "I".into()), (Role::User, "A".into()),
            (Role::Assistant, "D".into()), (Role::System, "R".into()), (Role::System, "O".into()), (Role::User, "B".into()),
            (Role::User, "C".into()), (Role::User, "N".into()), (Role::User, "Z".into()), (Role::Assistant, "E".into())]);

        let index = prompt.add(message(Role::System, &js::s("inlay instruction"), &budget).unwrap());
        prompt.groups.post_everything.push(index);
        Placement::new(vec![
            fragment("depth", 0.0, Role::Assistant, "assistant one"),
            fragment("depth", -0.0, Role::System, "system"),
            fragment("depth", 0.0, Role::Assistant, "assistant two"),
            fragment("depth", 0.0, Role::User, "user"),
        ]).depth_zero(&mut ctx, &mut prompt).unwrap();
        let contents: Vec<_> = prompt.groups.post_everything.iter().map(|index| {
            String::from_utf16_lossy(&prompt.arena[*index].content.units().collect::<Vec<_>>())
        }).collect();
        assert_eq!(contents, ["inlay instruction", "system", "user", "assistant one", "assistant two"]);
    }

    #[test]
    fn owned_prompt_reads_stored_lore_but_refuses_selected_modules_before_selection() {
        for field in ["globalLore", "localLore"] {
            let (mut replay, budget) = base_replay(|_, _, _| {});
            set(&mut replay.input.root, "loreBookDepth", "10", &budget);
            set(&mut replay.input.root, "loreBookToken", "1000", &budget);
            set(&mut replay.input.character, "loreSettings", r#"{"recursiveScanning":false}"#, &budget);
            let record = if field == "globalLore" { &mut replay.input.character } else { &mut replay.input.conversation };
            set(record, field, &format!("[{LORE_LEAD}]"), &budget);
            let input = risunest_lorebook::selector::LoreInput::from_records(&replay.input.root,
                &replay.input.character, &replay.input.conversation, &budget).unwrap();
            replay.stages.lore = Box::new(risunest_lorebook::selector::LoreSelection::with_policy(input, Passthrough,
                lore_counter(risunest_tokenizer::id::TokenizerId::Cl100kBase), risunest_regex::engine::JsPatternEngine::default(),
                risunest_ir::rng::Tape::new(Vec::new()), risunest_lorebook::selector::LorePolicy::Owned));
            let mut machine = PromptMachine::with_policy(replay.input, replay.stages, PromptPolicy::Owned);
            let mut step = machine.start(&budget).unwrap();
            while let Step::NeedsHost(HostRequest::PluginTokenizer { .. }) = step {
                step = machine.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap();
            }
            let Step::Done(PromptOutcome::Ready(output)) = step else { panic!("{step:?}") };
            assert!(output.messages.iter().any(|message| message.content.units().collect::<Vec<_>>() == js::s("Lead.")), "{field}");
            let effects: Vec<_> = output.effects.into_iter().filter(|effect| matches!(effect, Effect::ChatVariable { .. })).collect();
            assert_lore_prefix(&effects, &["__internal_ka_lead"]);
            assert!(machine.take_effects().is_empty());
        }
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.lore = Box::new(UnreachedLore);
        set(&mut replay.input.root, "modules", r#"[{"id":"selected"}]"#, &budget);
        set(&mut replay.input.character, "modules", r#"["selected"]"#, &budget);
        let mut machine = PromptMachine::with_policy(replay.input, replay.stages, PromptPolicy::Owned);
        assert_eq!(machine.start(&budget).unwrap_err(), StageError::Invalid("modules".into()));
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn captured_modules_admit_every_contribution_they_can_hold() {
        use risunest_records::modules::ModuleSources;
        let (mut replay, budget) = base_replay(|_, _, _| {});
        // The app classifies a text MCP URL by tool kind before the machine runs.
        set(&mut replay.input.root, "modules", r#"[{"id":7,"trigger":[{}],"assets":true,"customModuleToggle":"toggle=Toggle","mcp":{"url":"https://example.invalid"},"cjs":"unused","lowLevelAccess":true,"hideIcon":true,"backgroundEmbedding":"unused","regex":"excluded"}]"#, &budget);
        set(&mut replay.input.character, "modules", "[7]", &budget);
        let sources = ModuleSources::for_conversation(&replay.input.root, &replay.input.character, &replay.input.conversation, &budget).unwrap();
        let modules = SelectedModules::capture(&sources, None, &budget).unwrap();
        assert_eq!(modules.records().len(), 1);
        admit_selected_modules(&modules, &budget).unwrap();
        let mut machine = PromptMachine::with_captured_modules(replay.input, replay.stages, PromptPolicy::Owned, modules);
        let mut step = machine.start(&budget).unwrap();
        while let Step::NeedsHost(HostRequest::PluginTokenizer { .. }) = step {
            step = machine.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap();
        }
        assert!(matches!(step, Step::Done(PromptOutcome::Ready(_))), "{step:?}");
    }

    #[test]
    fn captured_module_images_follow_character_module_and_icon_precedence() {
        use risunest_records::modules::ModuleSources;
        let (mut replay, budget) = base_replay(|character, conversation, budget| {
            set(character, "modules", r#"["second","first"]"#, budget);
            set(character, "additionalAssets", r#"[["local","assets/local.png","png"]]"#, budget);
            set(character, "image", r#""assets/portrait.png""#, budget);
            set(conversation, "message", r#"[{"role":"user","chatId":"m",
                "data":"See {{asset_prompt::local}}{{asset_prompt::shared}}{{asset_prompt::icon}}{{asset_prompt::off}}."}]"#, budget);
        });
        replay.stages.text = Box::new(Passthrough);
        set(&mut replay.input.root, "modules", r#"[
            {"id":"inactive","assets":[["off","assets/off.png","png"]]},
            {"id":"first","assets":[["local","assets/wrong.png","png"],["shared","assets/first.png","png"],["shared","assets/duplicate.png","png"]]},
            {"id":"second","assets":[["shared","assets/second.png","png"],["icon","assets/icon.png","png"]]}
        ]"#, &budget);
        let sources = ModuleSources::for_conversation(&replay.input.root, &replay.input.character, &replay.input.conversation, &budget).unwrap();
        let modules = SelectedModules::capture(&sources, None, &budget).unwrap();
        set(&mut replay.input.root, "modules", "[]", &budget);
        let mut machine = PromptMachine::with_captured_modules(replay.input, replay.stages, PromptPolicy::Owned, modules);
        let outcome = drive_machine(&mut machine, &budget, |request| {
            let HostRequest::Inlay(InlayRead::AssetImage { path }) = request else { panic!("{request:?}") };
            HostReply::Inlay(InlayAnswer::Image { data: path, width: None, height: None })
        }).unwrap();
        let PromptOutcome::Ready(output) = outcome else { panic!("{outcome:?}") };
        let message = output.messages.iter().find(|row| row.content.equals_ascii(b"See .")).unwrap();
        let images: Vec<_> = message.multimodals.iter().flatten().map(|media| {
            let MultimodalData::Inline(data) = &media.data;
            data.as_unicode().unwrap()
        }).collect();
        assert_eq!(images, ["assets/local.png", "assets/first.png", "assets/icon.png"]);
    }

    #[test]
    fn captured_module_triggers_distinguish_selected_phases_and_keep_manual_target_order() {
        use risunest_records::modules::ModuleSources;
        let budget = budget();
        let root = parse_json(r#"{"modules":[
            {"id":"first","trigger":[{"type":"start","effect":[{"type":"runtrigger","value":"one"}]}]},
            {"id":"submitted","trigger":[{"type":"input","effect":[{"type":"runtrigger","value":"nested"}]}]},
            {"id":"reply","trigger":[{"type":"output","effect":[{"type":"setvar","var":"saved","value":"yes","operator":"="}]}]},
            {"id":"request","trigger":[{"type":"request","effect":[{"type":"v2RunTrigger","target":"skipped","indent":0},
                {"type":"v2GetRequestStateLength","outputVar":"n","indent":0}]}]},
            {"id":"second","trigger":[{"type":"start","effect":[{"type":"v2RunTrigger","target":"two","indent":0}]}]},
            {"id":"script","trigger":[{"type":"output","effect":[{"type":"triggerlua","code":"function onOutput(id) end"}]}]},
            {"id":"page","trigger":[{"type":"manual","comment":"one","effect":[{"type":"runtrigger","value":"three"}]},
                {"type":"display","effect":[{"type":"v2SetVar","var":"shown","value":"yes","operator":"="},{"type":7}]}]}
        ]}"#, &budget).unwrap();
        let classify = |ids: &str| {
            let ids = parse_json(ids, &budget).unwrap();
            let sources = ModuleSources { root: &root, chat_modules: Some(&ids), character_modules: None, bound_persona: None };
            let modules = SelectedModules::capture(&sources, None, &budget).unwrap();
            admit_selected_modules(&modules, &budget).unwrap()
        };
        let submitted = classify(r#"["submitted"]"#);
        assert!(!submitted.declarative_start && !submitted.declarative_request && !submitted.declarative_output && submitted.lua.as_slice().is_empty());
        let page = classify(r#"["page"]"#);
        assert!(!page.declarative_start && !page.declarative_request && !page.declarative_output && page.lua.as_slice().is_empty());
        assert_eq!(page.manual_targets.as_slice().iter().map(Text::as_unicode).collect::<Vec<_>>(), [Some("three")]);
        let reply = classify(r#"["reply"]"#);
        assert!(reply.declarative_output && !reply.declarative_start && !reply.declarative_request && reply.lua.as_slice().is_empty());
        let other = classify(r#"["second","script","first"]"#);
        assert!(other.declarative_start && !other.declarative_output);
        assert_eq!(other.lua.as_slice().len(), 1);
        let all = classify(r#"["second","reply","request","first","submitted"]"#);
        assert!(all.declarative_start && all.declarative_output && all.declarative_request);
        let names: Vec<_> = all.manual_targets.as_slice().iter().map(Text::as_unicode).collect();
        assert_eq!(names, [Some("one"), Some("nested"), Some("two")]);
    }

    #[test]
    fn a_module_trigger_led_by_a_script_runs_in_every_mode() {
        use risunest_records::modules::ModuleSources;
        let budget = budget();
        let classify = |trigger: &str| {
            let root = parse_json(&format!(r#"{{"modules":[{{"id":"m","lowLevelAccess":true,"trigger":[{trigger}]}}]}}"#), &budget).unwrap();
            let ids = parse_json(r#"["m"]"#, &budget).unwrap();
            let sources = ModuleSources { root: &root, chat_modules: Some(&ids), character_modules: None, bound_persona: None };
            admit_selected_modules(&SelectedModules::capture(&sources, None, &budget).unwrap(), &budget).unwrap()
        };
        let codes = |scripts: &OwnedVec<(Text, bool)>| scripts.as_slice().iter()
            .map(|(code, low)| (code.as_unicode().unwrap().to_owned(), *low)).collect::<Vec<_>>();
        let (setvar, lua) = (r#"{"type":"v2RunTrigger","target":"next"}"#, |code: &str| format!(r#"{{"type":"triggerlua","code":"{code}"}}"#));
        for (effects, modes, leading, embedded, targets) in [
            (format!(r#"{{"type":"triggercode"}},{setvar}"#), true, vec![], vec![], 1),
            (r#"{"type":"triggercode"}"#.into(), false, vec![], vec![], 0),
            (format!(r#"{{"type":"triggercode"}},{}"#, lua("a")), false, vec![], vec!["a"], 0),
            (format!("{},{setvar},{}", lua("a"), lua("b")), true, vec!["a"], vec!["b"], 1),
        ] {
            let found = classify(&format!(r#"{{"type":"request","effect":[{effects}]}}"#));
            assert_eq!([found.declarative_start, found.declarative_request, found.declarative_output], [modes; 3], "{effects}");
            assert_eq!(codes(&found.lua), leading.iter().map(|code| ((*code).into(), true)).collect::<Vec<_>>(), "{effects}");
            assert_eq!(codes(&found.embedded_lua), embedded.iter().map(|code| ((*code).into(), true)).collect::<Vec<_>>(), "{effects}");
            assert_eq!(found.manual_targets.as_slice().len(), targets, "{effects}");
        }
        // A script beside other effects follows the type of its trigger.
        let found = classify(&format!(r#"{{"type":"output","effect":[{setvar},{}]}}"#, lua("a")));
        assert!(found.declarative_output && !found.declarative_start && !found.declarative_request && found.lua.as_slice().is_empty());
        assert_eq!(codes(&found.embedded_lua), [("a".to_owned(), true)]);
    }

    #[test]
    fn captured_module_lore_uses_the_same_records_after_the_source_changes() {
        use risunest_records::modules::ModuleSources;
        let (mut replay, budget) = base_replay(|_, _, _| {});
        set(&mut replay.input.root, "loreBookDepth", "10", &budget);
        set(&mut replay.input.root, "loreBookToken", "1000", &budget);
        set(&mut replay.input.character, "loreSettings", r#"{"recursiveScanning":false}"#, &budget);
        set(&mut replay.input.root, "modules", &format!(r#"[{{"id":"selected","lorebook":[{LORE_LEAD}]}}]"#), &budget);
        set(&mut replay.input.character, "modules", r#"["selected"]"#, &budget);
        let sources = ModuleSources::for_conversation(&replay.input.root, &replay.input.character, &replay.input.conversation, &budget).unwrap();
        let modules = SelectedModules::capture(&sources, None, &budget).unwrap();
        set(&mut replay.input.root, "modules", "[]", &budget);
        let input = risunest_lorebook::selector::LoreInput::from_records_with_modules(&replay.input.root,
            &replay.input.character, &replay.input.conversation, &modules, &budget).unwrap();
        replay.stages.lore = Box::new(risunest_lorebook::selector::LoreSelection::with_policy(input, Passthrough,
            lore_counter(risunest_tokenizer::id::TokenizerId::Cl100kBase), risunest_regex::engine::JsPatternEngine::default(),
            risunest_ir::rng::Tape::new(Vec::new()), risunest_lorebook::selector::LorePolicy::Owned));
        let mut machine = PromptMachine::with_captured_modules(replay.input, replay.stages, PromptPolicy::Owned, modules);
        let mut step = machine.start(&budget).unwrap();
        while let Step::NeedsHost(HostRequest::PluginTokenizer { .. }) = step {
            step = machine.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap();
        }
        let Step::Done(PromptOutcome::Ready(output)) = step else { panic!("{step:?}") };
        assert!(output.messages.iter().any(|message| message.content.units().collect::<Vec<_>>() == js::s("Lead.")));
        let effects: Vec<_> = output.effects.into_iter().filter(|effect| matches!(effect, Effect::ChatVariable { .. })).collect();
        assert_lore_prefix(&effects, &["__internal_ka_lead"]);
    }

    #[test]
    fn default_machine_uses_effective_preset_integration_instead_of_root_mirror() {
        for integration in [None, Some("null"), Some(r#""""#)] {
            let (mut replay, budget) = base_replay(|_, _, _| {});
            set(&mut replay.input.root, "modules", r#"[{"id":"stale"}]"#, &budget);
            set(&mut replay.input.root, "moduleIntergration", r#""stale""#, &budget);
            let preset = replay.input.preset.get_or_insert_with(|| parse_json("{}", &budget).unwrap());
            preset.take(b"moduleIntergration", &budget).unwrap();
            if let Some(integration) = integration { set(preset, "moduleIntergration", integration, &budget); }
            let outcome = drive(replay, &budget, |request| panic!("unexpected host request: {request:?}")).unwrap();
            assert!(matches!(outcome, PromptOutcome::Ready(_)), "{outcome:?}");
        }
        let (mut replay, budget) = base_replay(|_, _, _| {});
        set(&mut replay.input.root, "modules", r#"[{"id":"selected"}]"#, &budget);
        let preset = replay.input.preset.get_or_insert_with(|| parse_json("{}", &budget).unwrap());
        set(preset, "moduleIntergration", r#""selected""#, &budget);
        assert_eq!(declined_at_start(replay, &budget), "modules");
    }

    #[test]
    fn default_machine_refuses_canonical_numeric_module_selection() {
        let (mut replay, budget) = base_replay(|_, _, _| {});
        set(&mut replay.input.root, "modules", r#"[{"id":7}]"#, &budget);
        set(&mut replay.input.character, "modules", "[7]", &budget);
        assert_eq!(declined_at_start(replay, &budget), "modules");
    }

    #[test]
    fn an_unsupported_input_found_after_a_host_request_ends_the_send() {
        // A hook that adds an inlay to each text it gets; the token counts and the hook calls went to the host first.
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.scripts = Box::new(HookScripts { hooks: 1, pending: None });
        let outcome = drive(replay, &budget, |request| {
            if matches!(&request, HostRequest::Inlay(InlayRead::Inlay { id }) if id.equals_ascii(b"x")) {
                return HostReply::Unsupported(Cow::Borrowed("hostRequest"));
            }
            let HostRequest::PluginHook { payload: Value::Text(text), .. } = request else { panic!("{request:?}") };
            let units = js::concat(&[&text.units().collect::<Vec<_>>(), &js::s("{{inlay::x}}")]);
            HostReply::Value(Value::Text(Text::from_units(&units, &crate::machine::tests::budget()).unwrap()))
        }).unwrap();
        assert!(matches!(&outcome, PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), effects } if name == "hostRequest" && effects.is_empty()),
            "{outcome:?}");
    }

    #[test]
    fn inlay_failure_keeps_the_host_message() {
        let (mut replay, budget) = base_replay(|_, conversation, budget| {
            set(conversation, "message", r#"[
                {"role":"user","chatId":"","data":"{{inlay::a}}"},
                {"role":"char","chatId":"","data":"Not reached."}
            ]"#, budget);
        });
        replay.stages.text = Box::new(Passthrough);
        let mut machine = PromptMachine::new(replay.input, replay.stages);
        let result = drive_machine(&mut machine, &budget, |request| {
            assert!(matches!(&request, HostRequest::Inlay(InlayRead::Inlay { id }) if id.equals_ascii(b"a")));
            assert!(!request.kind().commits());
            HostReply::Inlay(InlayAnswer::Failed { message: Text::from_str("caption failed", &budget).unwrap() })
        });
        assert_eq!(result.unwrap_err(), StageError::Host(js::s("caption failed")));
        assert!(matches!(machine.take_effects().as_slice(),
            [Effect::Message(MessageEdit::SetId { index: 0.0, chat_id })] if chat_id.len_units() != 0));
    }

    /// A start trigger that writes `drained`, asks for a token count, then writes `after` and fails with the reply's
    /// message. Its writes leave only through `take_effects`, as a `TriggerRun`'s do.
    struct FailingCount { effects: Vec<Effect> }
    impl TriggerRunner for FailingCount {
        fn run(&mut self, _: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            self.effects.push(Effect::ChatVariable { name: Text::from_str("drained", budget)?, value: Value::Text(Text::from_str("1", budget)?) });
            Ok(Step::NeedsHost(HostRequest::PluginTokenizer { text: Text::from_str("trigger prompt", budget)? }))
        }
        fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            self.effects.push(Effect::ChatVariable { name: Text::from_str("after", budget)?, value: Value::Text(Text::from_str("2", budget)?) });
            let HostReply::Failed { message } = reply else { return Err(invalid("reply")) };
            Err(StageError::Host(message.units().collect()))
        }
        fn take_effects(&mut self) -> Vec<Effect> { std::mem::take(&mut self.effects) }
    }

    /// A start trigger whose admission declines. Its run declines the same way, as a `TriggerRun`'s does.
    struct DeclinedStart;
    impl TriggerRunner for DeclinedStart {
        fn run(&mut self, _: TriggerRequest, _: &Budget) -> Result<Step<TriggerOutput>, StageError> { Err(unsupported("trigger-effect-v2UpdateGUI")) }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<TriggerOutput>, StageError> { Err(invalid("resume")) }
        fn admit(&self, request: &TriggerRequest, _: &Budget) -> Result<(), StageError> {
            assert_eq!(request.mode, TriggerMode::Start);
            Err(unsupported("trigger-effect-v2UpdateGUI"))
        }
    }

    #[test]
    fn a_start_trigger_that_declines_in_admission_declines_the_send_before_any_host_request() {
        // The base replay counts tokens through the host before the start trigger runs.
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.triggers = Box::new(DeclinedStart);
        let mut machine = PromptMachine::new(replay.input, replay.stages);
        let result = machine.start(&budget);
        assert!(matches!(&result, Err(StageError::Unsupported(name)) if name == "trigger-effect-v2UpdateGUI"), "{result:?}");
        assert!(machine.take_effects().is_empty());
    }

    /// A start trigger that admits and then meets an input it does not run, as a `TriggerRun` does with a variable name
    /// CBS produced.
    struct DeclinedWhileRunning;
    impl TriggerRunner for DeclinedWhileRunning {
        fn run(&mut self, _: TriggerRequest, _: &Budget) -> Result<Step<TriggerOutput>, StageError> { Err(unsupported("trigger-early-return")) }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<TriggerOutput>, StageError> { Err(invalid("resume")) }
    }

    /// CBS whose first prompt parse outside the current-chat pass also writes a variable.
    struct FirstParseWrites { inner: Box<dyn TextProcessor + Send>, written: Arc<std::sync::atomic::AtomicBool> }
    impl TextProcessor for FirstParseWrites {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            let mut output = self.inner.process(input, context, budget)?;
            if !context.run_var && context.chat_index == -1 && !self.written.swap(true, std::sync::atomic::Ordering::SeqCst) {
                output.effects.push(Effect::ChatVariable { name: Text::from_str("parsed", budget)?, value: Value::Text(Text::from_str("1", budget)?) });
            }
            Ok(output)
        }
        fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> { self.inner.apply(effect, budget) }
    }

    #[test]
    fn a_decline_after_only_token_counts_leaves_the_send_to_ts() {
        // The base replay counts tokens through the plugin tokenizer before the start trigger runs, and CBS has written
        // a variable by then. TS can count again and makes the write again, so the decline still leaves the send to TS.
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.triggers = Box::new(DeclinedWhileRunning);
        let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
        let written = Arc::new(std::sync::atomic::AtomicBool::new(false));
        replay.stages.text = Box::new(FirstParseWrites { inner, written: written.clone() });
        let mut machine = PromptMachine::new(replay.input, replay.stages);
        let mut counts = 0;
        let mut step = machine.start(&budget);
        while let Ok(Step::NeedsHost(HostRequest::PluginTokenizer { .. })) = step {
            counts += 1;
            step = machine.resume(HostReply::Tokens(vec![0.0]), &budget);
        }
        assert!(counts > 0, "no token count went out before the trigger: {step:?}");
        assert!(written.load(std::sync::atomic::Ordering::SeqCst), "CBS wrote nothing before the trigger");
        assert!(matches!(&step, Err(StageError::Unsupported(name)) if name == "trigger-early-return"), "{step:?}");
        assert!(machine.take_effects().is_empty());
        // After a plugin hook, which TS would call again, the same decline ends the send with the write CBS made.
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.triggers = Box::new(DeclinedWhileRunning);
        replay.stages.scripts = Box::new(HookScripts { hooks: 1, pending: None });
        let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
        replay.stages.text = Box::new(FirstParseWrites { inner, written: Default::default() });
        let outcome = drive(replay, &budget, |request| match request {
            HostRequest::PluginHook { payload, .. } => HostReply::Value(payload),
            other => panic!("{other:?}"),
        }).unwrap();
        let PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), effects } = &outcome else { panic!("{outcome:?}") };
        assert_eq!(name, "trigger-early-return");
        let written: Vec<(String, String)> = effects.iter().filter_map(|effect| match effect {
            Effect::ChatVariable { name, value: Value::Text(value) } => Some((String::from_utf16_lossy(&name.units().collect::<Vec<_>>()),
                String::from_utf16_lossy(&value.units().collect::<Vec<_>>()))),
            _ => None,
        }).collect();
        assert_eq!(written, [("parsed".to_string(), "1".to_string())], "{effects:?}");
    }

    /// The variables CBS has been given, by name.
    struct AppliedText { inner: Box<dyn TextProcessor + Send>, applied: Arc<Mutex<Vec<String>>> }
    impl TextProcessor for AppliedText {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            self.inner.process(input, context, budget)
        }
        fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
            if let Effect::ChatVariable { name, .. } = effect { self.applied.lock().unwrap().push(String::from_utf16_lossy(&name.units().collect::<Vec<_>>())); }
            self.inner.apply(effect, budget)
        }
    }

    /// A start trigger that reads what it was given before it ran: its `start` system prompt names each change, and it
    /// writes `own` when it runs.
    struct ReadsApplied { applied: Vec<String>, ran: bool }
    impl TriggerRunner for ReadsApplied {
        fn run(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
            self.ran = true;
            let empty = || Text::from_str("", budget);
            let start = Text::from_str(&format!("applied: {}", self.applied.join(",")), budget)?;
            let own = Effect::ChatVariable { name: Text::from_str("own", budget)?, value: Value::Text(Text::from_str("1", budget)?) };
            Ok(Step::Done(TriggerOutput { system_prompt_start: start, system_prompt_history_end: empty()?, system_prompt_end: empty()?,
                effects: vec![own], tokens: 0, stop_sending: false, send_ai_prompt: false, display: None, temp_vars: request.temp_vars,
                current_trigger_id: None }))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<TriggerOutput>, StageError> { Err(invalid("resume")) }
        fn apply(&mut self, effect: &Effect, _: &Budget) -> Result<(), StageError> {
            assert!(!self.ran, "a change after the run started: {effect:?}");
            self.applied.push(match effect {
                Effect::ChatVariable { name, .. } => String::from_utf16_lossy(&name.units().collect::<Vec<_>>()),
                other => format!("{other:?}"),
            });
            Ok(())
        }
    }

    #[test]
    fn the_start_trigger_reads_the_writes_made_before_it() {
        // TS's current-chat pass stores its CBS writes before the start trigger runs (`runCurrentChatFunction`,
        // `src/ts/process/index.svelte.ts:1322`; `runTrigger` at `:1863`), and the trigger reads them through the session
        // (`getVar`, `src/ts/process/triggers.ts:1339-1345`; `scriptConversationAccess.ts:93-104`). The trigger's own
        // writes and `lastMemory`, recorded after it ran, are not handed back.
        let (mut replay, budget) = base_replay(|_, _, _| {});
        replay.stages.triggers = Box::new(ReadsApplied { applied: Vec::new(), ran: false });
        let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
        replay.stages.text = Box::new(FirstParseWrites { inner, written: Default::default() });
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        let contents = contents(&outcome);
        assert!(contents.contains(&"system:applied: parsed".to_string()), "{contents:?}");
    }

    #[test]
    fn the_real_start_trigger_reads_the_writes_made_before_it() {
        // The same hand-off as above, through `start_triggers`: CBS writes `parsed` in the prompt parse, the machine
        // absorbs it before the trigger starts, and the real runner's `var` condition sees it as `scriptstate.$parsed`.
        let trigger = r#"[{"comment":"","type":"start","conditions":[{"type":"var","var":"parsed","operator":"=","value":"1"}],"effect":[{"type":"setvar","operator":"=","var":"seen","value":"yes"}]}]"#;
        let seen = |writes_first: bool| {
            let (mut replay, budget) = base_replay(|character, _, budget| set(character, "triggerscript", trigger, budget));
            replay.stages.triggers = start_triggers(&replay.input, &budget);
            if writes_first {
                let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
                replay.stages.text = Box::new(FirstParseWrites { inner, written: Default::default() });
            } else {
                replay.stages.text = Box::new(Passthrough);
            }
            let PromptOutcome::Ready(output) = drive(replay, &budget, |request| panic!("{request:?}")).unwrap() else { panic!("not ready") };
            output.effects.iter().any(|effect| matches!(effect, Effect::ChatVariable { name, value: Value::Text(value) }
                if name.equals_ascii(b"seen") && value.equals_ascii(b"yes")))
        };
        assert!(seen(true), "the trigger did not read the write made before it");
        assert!(!seen(false), "the trigger ran without a write before it");
    }

    #[test]
    fn a_trigger_that_fails_after_a_host_request_keeps_the_writes_ts_stores() {
        let (mut replay, budget) = base_replay(|_, _, _| {});
        let applied = Arc::new(Mutex::new(Vec::new()));
        let inner = std::mem::replace(&mut replay.stages.text, Box::new(Passthrough));
        replay.stages.text = Box::new(AppliedText { inner, applied: applied.clone() });
        replay.stages.triggers = Box::new(FailingCount { effects: Vec::new() });
        let mut machine = PromptMachine::new(replay.input, replay.stages);
        let mut step = machine.start(&budget);
        let result = loop {
            step = match step {
                Ok(Step::NeedsHost(HostRequest::PluginTokenizer { text })) if text.equals_ascii(b"trigger prompt") => {
                    // The write made before the request reaches CBS before the host answers.
                    assert!(applied.lock().unwrap().iter().any(|name| name == "drained"), "{applied:?}");
                    machine.resume(HostReply::Failed { message: Text::from_str("tokenizer down", &budget).unwrap() }, &budget)
                }
                Ok(Step::NeedsHost(HostRequest::PluginTokenizer { .. })) => machine.resume(HostReply::Tokens(vec![0.0]), &budget),
                other => break other,
            };
        };
        assert!(matches!(&result, Err(StageError::Host(message)) if *message == js::s("tokenizer down")), "{result:?}");
        let written: Vec<String> = machine.take_effects().iter().filter_map(|effect| match effect {
            Effect::ChatVariable { name, .. } => Some(String::from_utf16_lossy(&name.units().collect::<Vec<_>>())),
            _ => None,
        }).collect();
        assert_eq!(written, ["drained", "after"]);
        assert!(machine.take_effects().is_empty());
    }

    #[test]
    fn start_while_a_host_request_is_pending_keeps_the_run() {
        let (fresh, budget) = base_replay(|_, _, _| {});
        let expected = contents(&drive(fresh, &budget, |request| panic!("{request:?}")).unwrap());
        let (replay, _) = base_replay(|_, _, _| {});
        let mut machine = PromptMachine::new(replay.input, replay.stages);
        let Ok(Step::NeedsHost(HostRequest::PluginTokenizer { .. })) = machine.start(&budget) else { panic!("a token count first") };
        assert!(matches!(machine.start(&budget), Err(StageError::Invalid(_))));
        let mut step = machine.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap();
        while let Step::NeedsHost(request) = step {
            assert!(matches!(request, HostRequest::PluginTokenizer { .. }), "{request:?}");
            step = machine.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap();
        }
        let Step::Done(outcome) = step else { unreachable!() };
        assert_eq!(contents(&outcome), expected);
    }

    #[test]
    fn stored_prompt_text_normalizes_primitives_and_containers() {
        let (mut replay, budget) = base_replay(|character, conversation, budget| {
            set(character, "desc", "12", budget);
            set(character, "systemPrompt", r#""{{original}}Set up the scene.""#, budget);
            set(character, "globalLore", "{}", budget);
            set(conversation, "note", "false", budget);
        });
        replay.input.preset = None;
        for (key, json) in [("additionalPrompt", "null"), ("descriptionPrefix", "7"), ("promptPreprocess", "true"),
            ("mainPrompt", "[1,2]"), ("globalNote", "true"), ("promptTemplate", "{}"), ("promptSettings", "7")] {
            set(&mut replay.input.root, key, json, &budget);
        }
        replay.stages.text = Box::new(Passthrough);
        let contents = contents(&drive(replay, &budget, |request| panic!("{request:?}")).unwrap());
        assert_eq!(contents[0], "system:Set up the scene.\nThe assistant must act as {{char}}. user is {{user}}.");
        assert!(contents.contains(&"system:712".to_string()), "{contents:?}");
        assert!(contents.iter().any(|entry| entry.contains("true")), "{contents:?}");
        assert!(contents.iter().any(|entry| entry.contains("false")), "{contents:?}");
    }

    #[test]
    fn normalized_history_ids_keep_the_stored_value_in_last_memory() {
        let (mut replay, budget) = base_replay(|_, conversation, budget| {
            set(conversation, "message", r#"[
                {"data":"Skipped.","chatId":"skipped","disabled":"allBefore"},
                {"role":7,"data":42,"chatId":9},
                {"role":"user","data":"Follow-up.","chatId":"current"}
            ]"#, budget);
        });
        let preset = replay.input.preset.as_mut().unwrap();
        set(preset, "promptTemplate", r#"[null,{"type":"chat","rangeStart":"0","rangeEnd":"end"},{"type":"cache","depth":"1","role":"all"}]"#, &budget);
        set(preset, "promptSettings", r#"{"trimStartNewChat":true,"maxThoughtTagDepth":{}}"#, &budget);
        set(preset, "maxContext", r#""4000""#, &budget);
        set(preset, "maxResponse", "{}", &budget);
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        assert_eq!(contents(&outcome), ["assistant:42", "user:Follow-up."]);
        let PromptOutcome::Ready(output) = outcome else { unreachable!() };
        assert_eq!(output.max_context, 4000.0);
        assert_eq!(output.max_tokens, 500.0);
        assert_eq!(changes(&output.effects), ["lastMemory:9"]);
        assert!(output.messages[0].memo.as_ref().unwrap().equals_ascii(b"9"));
        assert_eq!(output.messages[0].cache_point, None);
        assert_eq!(output.messages[1].cache_point, Some(true));
    }

    #[test]
    fn malformed_chat_ml_fields_do_not_hide_the_other_cards() {
        let prepare = |card: &str| {
            let (mut replay, budget) = base_replay(|_, _, _| {});
            let template = format!(r#"[{{"type":"chatML","text":{card}}},{{"type":"chat","rangeStart":0,"rangeEnd":"end"}}]"#);
            set(replay.input.preset.as_mut().unwrap(), "promptTemplate", &template, &budget);
            drive(replay, &budget, |request| panic!("{request:?}"))
        };
        let output = prepare("42").unwrap();
        assert!(contents(&output).iter().any(|entry| entry.starts_with("user:")));
        assert!(matches!(prepare(r#""Missing the ChatML header.""#), Err(StageError::Invalid(name)) if name == "promptTemplate.chatML"));
    }

    #[test]
    fn absent_thought_depth_uses_the_default_and_a_text_index_selects_a_greeting() {
        let (mut replay, budget) = base_replay(|character, conversation, budget| {
            set(character, "alternateGreetings", r#"[17,"Later greeting."]"#, budget);
            set(conversation, "fmIndex", r#""1""#, budget);
            set(conversation, "message", r#"[{"role":"user","data":"<Thoughts>Keep thought.</Thoughts>Body.","chatId":"current"}]"#, budget);
        });
        let preset = replay.input.preset.as_mut().unwrap();
        set(preset, "promptTemplate", r#"[{"type":"chat","rangeStart":0,"rangeEnd":"end"}]"#, &budget);
        set(preset, "promptSettings", r#"{"maxThoughtTagDepth":{},"postEndInnerFormat":5}"#, &budget);
        let outcome = drive(replay, &budget, |request| panic!("{request:?}")).unwrap();
        let PromptOutcome::Ready(output) = outcome else { panic!("{outcome:?}") };
        assert!(output.messages.iter().any(|entry| entry.content.equals_ascii(b"Later greeting.")));
        let user = output.messages.iter().find(|entry| entry.role == Role::User).unwrap();
        assert!(user.content.equals_ascii(b"Body."));
        assert!(user.thoughts.as_ref().unwrap()[0].equals_ascii(b"Keep thought."));
        assert!(output.messages.last().unwrap().content.equals_ascii(b"5"));
    }

    /// CBS that leaves every text as it is.
    struct Passthrough;
    impl TextProcessor for Passthrough {
        fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            Ok(TextOutput { text: input.copy(budget)?, effects: Vec::new() })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }
}
