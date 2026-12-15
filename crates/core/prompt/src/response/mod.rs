//! Response application: trimming, thoughts, multiple outputs, incomplete removal, emotion and inlay policy.
//!
//! [`ResponseStage`] is what `applyGenerationResponse` (`src/ts/process/generationResponseApplication.ts:336-579`) does
//! with a buffered provider reply, with the callbacks `sendChat` wires (`src/ts/process/index.svelte.ts:2861-2950`),
//! until it hands `{ result, emoChanged, resendChat }` back. For each output, in order:
//!
//! 1. `processOutput`: the `editoutput` scripts ([`OutputScripts`], `processScriptFull` over the trimmed text, which
//!    yields the Lua edit listeners and the plugin hooks as host requests) at `chat.message.length`. The first output of
//!    a continue runs them twice: on the reply alone, whose result is discarded, then on the continued message's data
//!    plus the reply at that message's index.
//! 2. `trimUntilPunctuation` when `removeIncompleteResponse` is on, then the emotion inlay.
//! 3. The commit: the first output is appended (or replaces the continued message); with two or more outputs each one
//!    becomes a response variant of it (`precomputedResponseVariants`). A multiline reply with no outputs commits
//!    nothing and keeps the last message as its output target (`legacyFallbackTarget`).
//!
//! Then the current-chat pass parses every stored message with `runVar` ([`ResponseStages::text`]), the output trigger
//! runs ([`OutputTriggers`], `runTrigger(char, 'output')`), and the output message is found again by its `chatId`.
//!
//! The stage answers the `@@repeat_back` conversation reads itself from the conversation as it stands. Every other
//! host request comes out of [`ResponseStage::start`] or [`ResponseStage::resume`]. Effects are delivered as a
//! `TriggerRunner` delivers them: [`ResponseStage::take_effects`] moves the undelivered prefix out (before answering a
//! host request, or after an error), and the outcome carries the rest. The owner applies them in order with
//! [`apply_effect`] before it answers a request, as TS commits each change before the next call.
//!
//! When buffered `processOutput` throws (a plugin hook that throws, a failed host call, a limit), the stage records the
//! trimmed raw text (`fallbackData`) and returns the error. This includes a script run's `Unsupported` after a host
//! request or effect, which becomes `Invalid("<name>-after-host")`. Cancellation and adapter misuse have no fallback.
//! For a streamed script failure the owner retains its last processed publication.
//!
//! Declines, checked over the stored data before the first host request and the first effect: `groupChat`,
//! `chatOutput` (registered `pluginV2.chatOutput` listeners, which run after the output trigger),
//! `inlayImageGeneration` (`viewScreen: 'imggen'` starts image generation and commits its result later) and
//! `outputTrigger` (a character or module trigger that runs in output mode, without [`OutputTriggers`]), plus the
//! declines of [`OutputScripts`] runs and of [`OutputTriggers::admit`].

mod conversation;
mod text;

pub use conversation::{apply_conversation_effect, apply_effect, preview_repeat_back_source, tracked_reroll_placement, RerollPlacement};
pub(crate) use conversation::repeat_back_source;
use conversation::tracked_reroll;
pub use text::{auto_continue_tokens, inlay_emotion, risu_escape, trim_until_punctuation};

use crate::machine::{invalid, unsupported};
use conversation::{message_id, messages, Commit};
use risunest_ir::budget::Charge;
use risunest_ir::chat::MessageRole;
use risunest_ir::clock::Clock;
use risunest_ir::stage::{
    CbsConditions, ConversationRead, Effect, HostReply, HostRequest, MessageEdit, ScriptMode, ScriptOutput, ScriptRequest,
    ScriptRunner, StageError, Step, TextContext, TextProcessor, TriggerCbsVariables, TriggerMode, TriggerOutput,
    TriggerRequest, TriggerRunner,
};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_records::root::is_text;
use std::borrow::Cow;

/// A provider reply (`requestDataResponse`).
#[derive(Debug)]
pub enum Reply {
    /// `{ type: 'success', result }`: one output with the role `char`. Only a string `result` is a reply: the owner
    /// declines any other so that TS applies it, since `reformatContent` throws on it and TS commits the coerced
    /// `'' + result` as the output before rethrowing.
    Success(Text),
    /// `{ type: 'multiline', result }`: `[role, text]` pairs. Only the first is stored, and with two or more each one
    /// becomes a response variant.
    Multiline(Vec<(MessageRole, Text)>),
    /// A completed ordinary stream. `previous` is the latest text published to the transient output row,
    /// or empty before the first publication. It is visible to script CBS but only the final output is stored.
    Streamed { cumulative: Text, previous: Text },
    /// EOF without a single snapshot leaves the stream's initial row and runs no output scripts.
    EmptyStream,
}

/// What the stage reads from the settings and the plugin registry.
#[derive(Debug, Default)]
pub struct ResponseSettings {
    pub remove_incomplete_response: bool,
    /// `pluginV2.chatOutput.size`.
    pub output_listeners: usize,
    /// The send's chatroom is a group (`nowChatroom.type === 'group'`), whose speaking member CBS cannot name.
    pub group_chat: bool,
}

#[derive(Debug)]
pub struct ResponseInput {
    /// The speaking character as stored (`currentChar`): the stage reads `inlayViewScreen`, `viewScreen`,
    /// `triggerscript`, `firstMessage` and `alternateGreetings`; the owner builds the stages from the rest.
    pub character: Value,
    /// `getModuleTriggers()`.
    pub module_triggers: Vec<Value>,
    /// The selected chat with the physically loaded rows.
    pub conversation: Value,
    /// Absolute index of its first loaded row.
    pub history_start: usize,
    pub reply: Reply,
    pub continue_generation: bool,
    /// The send's `generationId`, the output message's `chatId`.
    pub generation_id: Text,
    /// `sayingCharacterId`.
    pub saying: Text,
    pub generation_info: Value,
    pub prompt_info: Value,
    pub settings: ResponseSettings,
}

/// One `@@emo` match of a script run. The owner updates `CharEmotion[char.chaId]` from it: it drops the oldest of more
/// than four stored entries, then appends `[name, image, Date.now()]` when `image` is set
/// (`src/ts/process/scripts.ts:950-968`).
#[derive(Debug)]
pub struct Emotion {
    pub name: Text,
    /// `None` for a name the character has no image for.
    pub image: Option<Text>,
}

/// The `editoutput` runs of `processScriptFull` (`risunest_regex::Runner` through an owner adapter).
pub trait OutputScripts: ScriptRunner {
    /// `chat.message.length` for the next run, which `@@inject` indexes; `false` while a run waits for the host.
    fn set_message_count(&mut self, count: usize) -> bool;
    /// The `@@emo` matches of the run that finished last, in order.
    fn take_emotions(&mut self, budget: &Budget) -> Result<Vec<Emotion>, StageError>;
    /// Feeds an output commit or transient stream row to the CBS the scripts parse.
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError>;
}

/// Runs an ordinary stream's semantic preview with a reusable, independent, cache-disabled script runtime.
/// Its CBS context includes the caller's transient output row at `absolute_index`. Admission must restrict it to
/// host-free, non-mutating scripts. The caller discards the runtime if it requests a host or returns effects.
pub fn stream_snapshot(scripts: &mut dyn OutputScripts, cumulative: &Text, absolute_index: usize,
    remove_incomplete_response: bool, budget: &Budget) -> Result<Text, StageError> {
    stream_snapshot_text(stream_snapshot_run(scripts, cumulative, absolute_index, remove_incomplete_response, budget)?)
}

/// [`stream_snapshot`] for a caller that answers the run's host requests itself with `scripts.resume`, then passes
/// the last step to [`stream_snapshot_text`].
pub fn stream_snapshot_run(scripts: &mut dyn OutputScripts, cumulative: &Text, absolute_index: usize,
    remove_incomplete_response: bool, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
    let snapshot;
    let input = if remove_incomplete_response {
        snapshot = trim_until_punctuation(cumulative, budget)?;
        &snapshot
    } else { cumulative };
    let input = input.trim(budget)?;
    let request = output_script_request(scripts, input, absolute_index as i64, absolute_index + 1)?;
    scripts.run(request, budget)
}

/// The preview text of a finished [`stream_snapshot_run`].
pub fn stream_snapshot_text(step: Step<ScriptOutput>) -> Result<Text, StageError> {
    match step {
        Step::Done(output) if output.effects.is_empty() => Ok(output.text),
        Step::Done(_) => Err(invalid("stream-snapshot-effects")),
        Step::NeedsHost(_) => Err(invalid("stream-snapshot-host")),
    }
}

fn output_script_request(scripts: &mut dyn OutputScripts, input: Text, chat_index: i64, message_count: usize)
    -> Result<ScriptRequest, StageError> {
    if !scripts.set_message_count(message_count) { return Err(invalid("response-scripts-busy")); }
    Ok(ScriptRequest { mode: ScriptMode::EditOutput, input, chat_index, conditions: CbsConditions::default() })
}

/// The output trigger (`runTrigger(char, 'output', { chat })`, `src/ts/process/triggers.ts:1153-1184`): the seam for
/// the trigger interpreter.
pub trait OutputTriggers {
    /// The declines the triggers show before any host request. The stage calls it in its admission when a trigger runs
    /// in output mode.
    fn admit(&mut self, character: &Value, conversation: &Value, module_triggers: &[Value], budget: &Budget) -> Result<(), StageError>;
    /// The run over `conversation`: the conversation as the current-chat pass left it, every earlier effect applied.
    fn runner(&mut self, conversation: &Value, budget: &Budget) -> Result<Box<dyn TriggerRunner + Send>, StageError>;
}

/// How the current-chat pass handles an unsupported or bounded CBS evaluation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PassPolicy {
    #[default]
    Strict,
    Defer,
}

#[derive(Debug)]
pub struct Deferred {
    /// The row's index in the supplied conversation.
    pub index: usize,
    /// The processor's registration or limit identifier.
    pub reason: Cow<'static, str>,
    _reason_charge: Option<Charge>,
}

pub struct ResponseStages {
    /// Defer requires a text processor that rolls back its writes on a failed evaluation.
    pub pass: PassPolicy,
    /// `risuChatParser` for the current-chat pass. The stage feeds it every chat variable and message change it did not
    /// make, as `Effect::ChatVariable` and `MessageEdit::{SetData, SetRole, Append}` (and the edits of the scripts).
    pub text: Box<dyn TextProcessor + Send>,
    pub scripts: Box<dyn OutputScripts + Send>,
    pub triggers: Option<Box<dyn OutputTriggers + Send>>,
    /// `Date.now()` for each commit's `time`.
    pub clock: Box<dyn Clock + Send>,
}

/// A change the owner stores, in order.
#[derive(Debug)]
pub enum ResponseEffect {
    /// A change from the scripts, the current-chat pass, the output trigger, or the reroll recovery
    /// (`Effect::ChatField` of `rerollRecovery`, which records each output commit while a reroll is generating).
    Conversation(Effect),
    /// `chat.message.push(message)`: the output message.
    AppendMessage(Value),
    /// `chat.message[index] = message`: the continued message, the output with its response variants, or a fallback.
    SetMessage { index: usize, message: Value },
    /// An `@@emo` match; it changes `CharEmotion`, not the conversation.
    Emotion(Emotion),
}

#[derive(Debug)]
pub struct ResponseApplied {
    /// `result`: the last buffered output after incomplete-sentence removal and inlay, or the last streamed snapshot
    /// after incomplete-sentence removal and before scripts.
    pub result: Text,
    /// `emoChanged` of the last output's script run.
    pub emotion_changed: bool,
    /// `resendChat`: the output trigger asked to send again.
    pub resend_chat: bool,
    /// The output message's index after the trigger.
    pub output: usize,
    /// What `output` names.
    pub target: OutputTarget,
    pub effects: Vec<ResponseEffect>,
    pub deferred: OwnedVec<Deferred>,
}

/// The message [`ResponseApplied::output`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTarget {
    /// The message the response appended or continued, whose `chatId` is the generation id.
    Committed,
    /// `legacyFallbackTarget`: a multiline reply with no results committed nothing and kept the last message.
    Tail,
    /// The same in a conversation without messages: `output` is the message count and names no message.
    Empty,
}

#[derive(Debug)]
pub enum ResponseOutcome {
    Applied(ResponseApplied),
    /// The output target was unavailable before or during response application.
    Stale { effects: Vec<ResponseEffect> },
}

/// The output message the stage commits to, followed as `GenerationConversationOperation` follows it: owned while the
/// message at its index has its `chatId`, and found again by that id after an edit that moves messages.
#[derive(Debug)]
struct Target { index: usize, id: Option<Text> }

/// `legacyFallbackTarget` (`captureGenerationTailFallbackOperation`), the output target of a multiline reply with no
/// results, taken before anything runs and never written. It is not the stage's [`Target`]: TS leaves `outputTarget`
/// unset, so only the refresh after the current-chat pass and the ownership check after the output trigger read it.
#[derive(Debug)]
enum Fallback {
    /// The last message (`continueLast`), followed by its `chatId`.
    Tail { index: usize, id: Option<Text> },
    /// No message to continue: owned while the conversation stays without messages.
    Empty,
}

enum Phase {
    Ready,
    /// A script run of `output` waits for the host; `second` is the continue's run on the continued message.
    Script { output: usize, second: bool },
    Trigger,
    Finished,
}

enum Event {
    Output,
    Script(Result<Step<ScriptOutput>, StageError>),
    Trigger(Result<Step<TriggerOutput>, StageError>),
    Finish,
    Stale,
}

pub struct ResponseStage {
    character: Value,
    module_triggers: Vec<Value>,
    conversation: Value,
    history_start: usize,
    outputs: Vec<(MessageRole, Text)>,
    multiline: bool,
    streamed: bool,
    stream_previous: Option<Text>,
    continue_generation: bool,
    generation_id: Text,
    saying: Text,
    generation_info: Value,
    prompt_info: Value,
    settings: ResponseSettings,
    stages: ResponseStages,
    trigger: Option<Box<dyn TriggerRunner + Send>>,
    phase: Phase,
    pending: Vec<ResponseEffect>,
    /// A host request was answered or an effect recorded, after which a decline can no longer fall back to TS.
    progressed: bool,
    next: usize,
    target: Option<Target>,
    fallback: Option<Fallback>,
    /// `continueBaseData`.
    base: Option<Text>,
    /// `multilineRerolls`.
    variants: Vec<Text>,
    result: Option<Text>,
    emotion_changed: bool,
    resend_chat: bool,
    deferred: Option<OwnedVec<Deferred>>,
}

/// `canRunTrigger` in output mode: the first effect is `triggercode` or `triggerlua`, or the type is `output`.
fn output_mode_trigger(trigger: &Value, budget: &Budget) -> Result<bool, StageError> {
    let first = match trigger.get(b"effect", budget)? { Some(Value::Array(effects)) => effects.as_slice().first(), _ => None };
    let kind = match first { Some(effect) => effect.get(b"type", budget)?, None => None };
    Ok(is_text(kind, "triggercode") || is_text(kind, "triggerlua") || is_text(trigger.get(b"type", budget)?, "output"))
}

fn concat(left: &Text, right: &Text, budget: &Budget) -> Result<Text, StageError> {
    let mut text = left.copy(budget)?;
    text.append(right)?;
    Ok(text)
}

impl ResponseStage {
    pub fn new(input: ResponseInput, stages: ResponseStages) -> Self {
        let ResponseInput { character, module_triggers, conversation, history_start, reply, continue_generation, generation_id, saying,
            generation_info, prompt_info, settings } = input;
        let streamed = matches!(reply, Reply::Streamed { .. } | Reply::EmptyStream);
        let (outputs, multiline, stream_previous) = match reply {
            Reply::EmptyStream => (Vec::new(), false, None),
            Reply::Success(text) => (vec![(MessageRole::Char, text)], false, None),
            Reply::Multiline(outputs) => (outputs, true, None),
            Reply::Streamed { cumulative, previous } => (vec![(MessageRole::Char, cumulative)], false, Some(previous)),
        };
        Self { character, module_triggers, conversation, history_start, outputs, multiline, continue_generation, generation_id, saying,
            streamed, stream_previous, generation_info, prompt_info, settings, stages, trigger: None, phase: Phase::Ready, pending: Vec::new(),
            progressed: false, next: 0, target: None, fallback: None, base: None, variants: Vec::new(), result: None,
            emotion_changed: false, resend_chat: false, deferred: None }
    }

    pub fn start(&mut self, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        if !matches!(self.phase, Phase::Ready) { return Err(invalid("response-started")); }
        self.phase = Phase::Finished;
        self.admit(budget)?;
        if self.streamed && self.outputs.is_empty() {
            let empty = Text::from_str("", budget)?;
            self.share_stream_slot(empty.copy(budget)?, budget)?;
            self.append_output(MessageRole::Char, &empty, budget)?;
            self.result = Some(empty);
        }
        if self.multiline && self.outputs.is_empty() {
            let rows = messages(&self.conversation, budget)?;
            self.fallback = Some(match rows.last() {
                Some(tail) => Fallback::Tail { index: rows.len() - 1, id: message_id(tail, budget)?.map(|id| id.copy(budget)).transpose()? },
                None => Fallback::Empty,
            });
        }
        self.drive(Event::Output, budget)
    }

    pub fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        let served = !matches!(reply, HostReply::Unsupported(_) | HostReply::Cancelled);
        let event = match self.phase {
            Phase::Script { .. } => Event::Script(self.stages.scripts.resume(reply, budget)),
            Phase::Trigger => Event::Trigger(self.trigger.as_mut().expect("trigger").resume(reply, budget)),
            Phase::Ready | Phase::Finished => return Err(invalid("response-resume")),
        };
        self.progressed |= served;
        self.drive(event, budget)
    }

    /// Buffered listeners commit their row and variable edits before regex runs. Keep those edits in the
    /// response draft even if processing the edited text later throws.
    pub fn resume_buffered_edit(&mut self, mut reply: HostReply, budget: &Budget)
        -> Result<Step<ResponseOutcome>, StageError> {
        if self.streamed || self.multiline || self.continue_generation || !matches!(self.phase, Phase::Script { .. }) {
            return Err(invalid("response-buffered-edit"));
        }
        if let HostReply::Lua(reply) = &mut reply {
            if reply.effects.iter().any(|effect| !matches!(effect, Effect::ChatVariable { .. }
                | Effect::Message(MessageEdit::SetData { data: Value::Text(_), .. }))) {
                return Err(invalid("response-buffered-edit-effect"));
            }
            let length = messages(&self.conversation, budget)?.len();
            for mut effect in std::mem::take(&mut reply.effects) {
                if let Effect::Message(MessageEdit::SetData { index, .. }) = &mut effect {
                    let Some(position) = risunest_records::edits::window_at_index(*index, self.history_start, length) else { continue };
                    *index = (self.history_start + position) as f64;
                }
                self.share(&effect, budget)?;
                self.record(ResponseEffect::Conversation(effect), budget)?;
            }
        }
        self.resume(reply, budget)
    }

    /// Moves the recorded, undelivered effects out.
    pub fn take_effects(&mut self) -> Vec<ResponseEffect> { std::mem::take(&mut self.pending) }

    /// The conversation with every effect recorded so far applied.
    pub fn conversation(&self) -> &Value { &self.conversation }

    /// Processed buffered outputs in order, including those reached before a later step failed.
    pub fn buffered_results(&self) -> &[Text] { &self.variants }

    fn admit(&mut self, budget: &Budget) -> Result<(), StageError> {
        if !matches!(self.character, Value::Object(_)) { return Err(invalid("character")); }
        let length = messages(&self.conversation, budget)?.len();
        if self.settings.group_chat { return Err(unsupported("groupChat")); }
        // A multiline reply with no results commits nothing, so neither the listeners nor the inlay run.
        let outputs = self.streamed || !self.outputs.is_empty();
        if outputs && self.settings.output_listeners > 0 { return Err(unsupported("chatOutput")); }
        if outputs && self.inlay(budget)? == Some(false) { return Err(unsupported("inlayImageGeneration")); }
        if self.output_trigger(budget)? {
            match self.stages.triggers.as_mut() {
                None => return Err(unsupported("outputTrigger")),
                Some(triggers) => triggers.admit(&self.character, &self.conversation, &self.module_triggers, budget)?,
            }
        }
        if self.streamed && self.continue_generation { return Err(invalid("streamed-continue")); }
        // `captureGenerationConversationOperation({ continueLast: true })` throws before any script runs; the first output
        // takes it, so a reply with none never does.
        if self.continue_generation && length == 0 && !self.outputs.is_empty() { return Err(invalid("continue-empty-conversation")); }
        Ok(())
    }

    /// `runInlayScreen`'s branch: `Some(true)` replaces emotion tags, `Some(false)` is image generation.
    fn inlay(&self, budget: &Budget) -> Result<Option<bool>, StageError> {
        if !self.character.get(b"inlayViewScreen", budget)?.is_some_and(Value::truthy) { return Ok(None); }
        let screen = self.character.get(b"viewScreen", budget)?;
        Ok(if is_text(screen, "emotion") { Some(true) } else if is_text(screen, "imggen") { Some(false) } else { None })
    }

    fn output_trigger(&self, budget: &Budget) -> Result<bool, StageError> {
        let character = match self.character.get(b"triggerscript", budget)? { Some(Value::Array(triggers)) => triggers.as_slice(), _ => &[] };
        for trigger in character.iter().chain(&self.module_triggers) {
            if output_mode_trigger(trigger, budget)? { return Ok(true); }
        }
        Ok(false)
    }

    fn drive(&mut self, event: Event, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        match self.events(event, budget) {
            Ok(Step::NeedsHost(request)) => Ok(Step::NeedsHost(request)),
            Ok(Step::Done(outcome)) => { self.phase = Phase::Finished; Ok(Step::Done(outcome)) }
            Err(error) => {
                self.phase = Phase::Finished;
                Err(match error {
                    StageError::Unsupported(name) if self.progressed => StageError::Invalid(Cow::Owned(format!("{name}-after-host"))),
                    error => error,
                })
            }
        }
    }

    fn events(&mut self, mut event: Event, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        loop {
            event = match event {
                Event::Output => {
                    budget.check()?;
                    if self.next == self.outputs.len() { self.after_outputs(budget)? } else { self.begin_output(budget)? }
                }
                Event::Script(step) => match step {
                    Ok(Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index }))) => {
                        let reply = if self.streamed {
                            preview_repeat_back_source(&self.conversation, &self.character, budget)?
                        } else {
                            repeat_back_source(&self.conversation, &self.character, None, chat_index - self.history_start as i64, budget)?
                        };
                        Event::Script(self.stages.scripts.resume(reply, budget))
                    }
                    Ok(Step::NeedsHost(request)) => return Ok(Step::NeedsHost(request)),
                    Ok(Step::Done(output)) => self.script_done(output, budget)?,
                    Err(error) => return Err(self.script_failed(error, budget)),
                },
                Event::Trigger(step) => {
                    let step = step.and_then(|step| { self.drain_trigger(budget)?; Ok(step) });
                    match step {
                        Ok(Step::NeedsHost(request)) => return Ok(Step::NeedsHost(request)),
                        Ok(Step::Done(output)) => {
                            for effect in output.effects { self.record(ResponseEffect::Conversation(effect), budget)?; }
                            self.resend_chat = output.send_ai_prompt;
                            Event::Finish
                        }
                        Err(error) => {
                            let _ = self.drain_trigger(budget);
                            return Err(error);
                        }
                    }
                }
                Event::Finish => return self.finish(budget),
                Event::Stale => return Ok(Step::Done(ResponseOutcome::Stale { effects: self.take_effects() })),
            };
        }
    }

    fn share_stream_slot(&mut self, previous: Text, budget: &Budget) -> Result<(), StageError> {
        self.share(&Effect::Message(MessageEdit::Append { role: MessageRole::Char, data: Value::Text(previous),
            chat_id: self.generation_id.copy(budget)? }), budget)
    }

    fn begin_output(&mut self, budget: &Budget) -> Result<Event, StageError> {
        let output = self.next;
        let length = messages(&self.conversation, budget)?.len();
        if let Some(previous) = self.stream_previous.take() {
            let raw = &self.outputs[0].1;
            let snapshot = if self.settings.remove_incomplete_response { trim_until_punctuation(raw, budget)? } else { raw.copy(budget)? };
            let input = snapshot.trim(budget)?;
            self.result = Some(snapshot);
            self.share_stream_slot(previous, budget)?;
            return self.run_script(output, false, input, (self.history_start + length) as i64, budget);
        }
        if output == 0 && self.continue_generation {
            let index = length - 1;
            let message = &messages(&self.conversation, budget)?[index];
            if message.object().is_none() { return Ok(Event::Stale); }
            let base = conversation::stored_text(message.get(b"data", budget)?, budget)?;
            let id = message_id(message, budget)?.map(|id| id.copy(budget)).transpose()?;
            self.base = Some(base);
            self.target = Some(Target { index, id });
        }
        let input = self.outputs[output].1.trim(budget)?;
        self.run_script(output, false, input, (self.history_start + length) as i64, budget)
    }

    /// Only the run's own errors are `processOutput` throws: the stage's are returned without the fallback commit.
    fn run_script(&mut self, output: usize, second: bool, input: Text, chat_index: i64, budget: &Budget) -> Result<Event, StageError> {
        let count = messages(&self.conversation, budget)?.len();
        let request = output_script_request(self.stages.scripts.as_mut(), input, chat_index,
            self.history_start + count + usize::from(self.streamed))?;
        self.phase = Phase::Script { output, second };
        Ok(Event::Script(self.stages.scripts.run(request, budget)))
    }

    /// A finished script run: its effects, then the continue's second run, or the output's commit.
    fn script_done(&mut self, output: ScriptOutput, budget: &Budget) -> Result<Event, StageError> {
        let Phase::Script { output: index, second } = self.phase else { return Err(invalid("response-script")) };
        let ScriptOutput { text, emotion_changed, effects } = output;
        for effect in effects {
            self.stages.text.apply(&effect, budget)?;
            let moves = conversation::moves_messages(&effect);
            self.record(ResponseEffect::Conversation(effect), budget)?;
            if moves { self.retarget(budget)?; }
        }
        for emotion in self.stages.scripts.take_emotions(budget)? { self.record(ResponseEffect::Emotion(emotion), budget)?; }
        let continuing = index == 0 && self.continue_generation;
        if continuing && !second {
            if !self.owned(budget)? { return Ok(Event::Stale); }
            let target = self.target.as_ref().expect("continued message").index;
            let input = concat(self.base.as_ref().expect("base"), &self.outputs[0].1, budget)?.trim(budget)?;
            return self.run_script(0, true, input, (self.history_start + target) as i64, budget);
        }
        let mut data = text;
        if !self.streamed {
            if self.settings.remove_incomplete_response { data = trim_until_punctuation(&data, budget)?; }
            if self.inlay(budget)? == Some(true) { data = inlay_emotion(&data, budget)?; }
        }
        self.emotion_changed = emotion_changed;
        if continuing {
            if !self.owned(budget)? { return Ok(Event::Stale); }
            let message = self.commit_fields().continued(self.target_message(budget)?, &data, budget)?;
            self.commit_target(message, budget)?;
        } else if index == 0 {
            let role = self.outputs[0].0;
            self.append_output(role, &data, budget)?;
        }
        if !self.streamed {
            self.variants.push(data.copy(budget)?);
            self.result = Some(data);
        }
        self.next = index + 1;
        Ok(Event::Output)
    }

    /// A buffered failure records the trimmed raw text. The stream owner already holds the last processed snapshot.
    fn script_failed(&mut self, error: StageError, budget: &Budget) -> StageError {
        if self.streamed { return error; }
        let Phase::Script { output, .. } = self.phase else { return error };
        match error {
            StageError::Cancelled => error,
            StageError::Unsupported(_) if !self.progressed => error,
            error => {
                // The commit sits in its own `try {} catch {}`.
                let _ = self.commit_fallback(output, budget);
                error
            }
        }
    }

    fn commit_fallback(&mut self, output: usize, budget: &Budget) -> Result<(), StageError> {
        let continuing = output == 0 && self.continue_generation;
        let raw = &self.outputs[output].1;
        let fallback = match (continuing, self.base.as_ref()) {
            (true, Some(base)) => concat(base, raw, budget)?.trim(budget)?,
            _ => raw.trim(budget)?,
        };
        if continuing {
            if self.owned(budget)? {
                let message = self.commit_fields().continued(self.target_message(budget)?, &fallback, budget)?;
                self.commit_target(message, budget)?;
            }
        } else if output == 0 {
            let role = self.outputs[0].0;
            self.append_output(role, &fallback, budget)?;
        } else if self.owned(budget)? {
            // `outputTarget.commitData(fallbackData)` on the first output's message.
            let message = conversation::with_data(self.target_message(budget)?, &fallback, budget)?;
            self.commit_target(message, budget)?;
        }
        Ok(())
    }

    /// The response variants, then the current-chat pass and the output trigger.
    fn after_outputs(&mut self, budget: &Budget) -> Result<Event, StageError> {
        if self.variants.len() > 1 {
            if !self.owned(budget)? { return Ok(Event::Stale); }
            let message = conversation::with_variants(self.target_message(budget)?, &self.variants, budget)?;
            self.commit_target(message, budget)?;
        }
        if self.target.is_some() && !self.owned(budget)? { return Ok(Event::Stale); }
        self.deferred = Some(self.current_chat_pass(budget)?);
        // `getOutputTarget()?.refresh()`: the fallback target is found again after the pass, whose writes stay.
        if self.fallback.is_some() && !self.fallback_owned(budget)? { return Ok(Event::Stale); }
        if !self.output_trigger(budget)? { return Ok(Event::Finish); }
        let Some(triggers) = self.stages.triggers.as_mut() else { return Err(unsupported("outputTrigger")) };
        let mut runner = triggers.runner(&self.conversation, budget)?;
        self.phase = Phase::Trigger;
        let step = runner.run(TriggerRequest { mode: TriggerMode::Output, display: None, manual_name: None, display_mode: false,
            temp_vars: None, trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope }, budget);
        self.trigger = Some(runner);
        Ok(Event::Trigger(step))
    }

    /// `runCurrentChatParserPass` (`src/ts/process/currentChatParserPass.ts:42-140`): `risuChatParser(message.data,
    /// { chara, runVar: true })` over every message in order, writing back the data that changed.
    fn current_chat_pass(&mut self, budget: &Budget) -> Result<OwnedVec<Deferred>, StageError> {
        let mut deferred = OwnedVec::new(budget)?;
        let length = messages(&self.conversation, budget)?.len();
        for index in 0..length {
            budget.check()?;
            let message = &messages(&self.conversation, budget)?[index];
            let data = conversation::stored_text(message.get(b"data", budget)?, budget)?;
            let context = TextContext { run_var: true, ..TextContext::default() };
            let output = match self.stages.text.process(&data, &context, budget) {
                Ok(output) => output,
                Err(error) if self.stages.pass == PassPolicy::Defer => {
                    let reason = match error {
                        StageError::Unsupported(reason) => reason,
                        StageError::Limit(reason) if matches!(reason.as_ref(), "text-units" | "work" | "owned-bytes") => reason,
                        error => return Err(error),
                    };
                    drop(data);
                    let _reason_charge = match &reason {
                        Cow::Owned(reason) => Some(budget.reserve_owned(reason.capacity())?),
                        Cow::Borrowed(_) => None,
                    };
                    deferred.push(Deferred { index, reason, _reason_charge })?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            for effect in output.effects { self.record(ResponseEffect::Conversation(effect), budget)?; }
            if !output.text.equals(&data) {
                let edit = Effect::Message(MessageEdit::SetData { index: (self.history_start + index) as f64, data: Value::Text(output.text) });
                self.stages.text.apply(&edit, budget)?;
                self.record(ResponseEffect::Conversation(edit), budget)?;
            }
        }
        Ok(deferred)
    }

    fn drain_trigger(&mut self, budget: &Budget) -> Result<(), StageError> {
        let effects = self.trigger.as_mut().map(|runner| runner.take_effects()).unwrap_or_default();
        for effect in effects { self.record(ResponseEffect::Conversation(effect), budget)?; }
        Ok(())
    }

    /// The output message found again by its id (`recaptureGenerationConversationOperation`). The fallback target is
    /// only checked for ownership after the trigger (`hasOutputOwnership()`), which follows the tail by its `chatId`.
    fn finish(&mut self, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        let mut output = None;
        let mut target = OutputTarget::Committed;
        if self.fallback.is_some() {
            if self.fallback_owned(budget)? {
                (output, target) = match &self.fallback {
                    Some(Fallback::Tail { index, .. }) => (Some(*index), OutputTarget::Tail),
                    _ => (Some(messages(&self.conversation, budget)?.len()), OutputTarget::Empty),
                };
            }
        } else {
            for (index, message) in messages(&self.conversation, budget)?.iter().enumerate() {
                if message_id(message, budget)?.is_some_and(|id| id.equals(&self.generation_id)) { output = Some(index); break; }
            }
        }
        let Some(output) = output else { return Ok(Step::Done(ResponseOutcome::Stale { effects: self.take_effects() })) };
        if self.streamed && self.inlay(budget)? == Some(true) {
            let row = &messages(&self.conversation, budget)?[output];
            let data = conversation::stored_text(row.get(b"data", budget)?, budget)?;
            let inlay = inlay_emotion(&data, budget)?;
            if !inlay.equals(&data) {
                let edit = Effect::Message(MessageEdit::SetData { index: (self.history_start + output) as f64, data: Value::Text(inlay) });
                self.record(ResponseEffect::Conversation(edit), budget)?;
            }
        }
        let result = match self.result.take() { Some(result) => result, None => Text::from_str("", budget)? };
        Ok(Step::Done(ResponseOutcome::Applied(ResponseApplied {
            result, emotion_changed: self.emotion_changed, resend_chat: self.resend_chat, output, target, effects: self.take_effects(),
            deferred: self.deferred.take().expect("current-chat pass"),
        })))
    }

    /// `refresh()` and `isOwned()` of the fallback target as an active conversation session answers them: the tail is
    /// the one message with its `chatId`, which it must have; the empty target holds while the conversation has no
    /// message.
    fn fallback_owned(&mut self, budget: &Budget) -> Result<bool, StageError> {
        let rows = messages(&self.conversation, budget)?;
        match &mut self.fallback {
            Some(Fallback::Tail { index, id: Some(id) }) => {
                let mut found = None;
                for (at, message) in rows.iter().enumerate() {
                    if !message_id(message, budget)?.is_some_and(|stored| stored.equals(id)) { continue; }
                    if found.is_some() { return Ok(false); }
                    found = Some(at);
                }
                let Some(at) = found else { return Ok(false) };
                *index = at;
                Ok(true)
            }
            Some(Fallback::Tail { id: None, .. }) => Ok(false),
            Some(Fallback::Empty) => Ok(rows.is_empty()),
            None => Err(invalid("response-fallback")),
        }
    }

    fn commit_fields(&self) -> Commit<'_> {
        Commit { saying: &self.saying, time: self.stages.clock.now_ms(), generation_info: &self.generation_info,
            prompt_info: &self.prompt_info, chat_id: &self.generation_id }
    }

    fn target_message(&self, budget: &Budget) -> Result<&Value, StageError> {
        let index = self.target.as_ref().ok_or_else(|| invalid("response-target"))?.index;
        messages(&self.conversation, budget)?.get(index).ok_or_else(|| invalid("response-target"))
    }

    /// `isOwned()`: the message at the target's index still has the target's `chatId`.
    fn owned(&self, budget: &Budget) -> Result<bool, StageError> {
        let Some(target) = &self.target else { return Ok(false) };
        let Some(message) = messages(&self.conversation, budget)?.get(target.index).filter(|message| message.object().is_some())
        else { return Ok(false) };
        Ok(match (message_id(message, budget)?, &target.id) {
            (Some(stored), Some(id)) => stored.equals(id),
            (None, None) => true,
            _ => false,
        })
    }

    /// After an edit that moves messages, the target is the first message with its id.
    fn retarget(&mut self, budget: &Budget) -> Result<(), StageError> {
        let Some(Target { id: Some(id), .. }) = &self.target else { return Ok(()) };
        let mut found = None;
        for (index, message) in messages(&self.conversation, budget)?.iter().enumerate() {
            if message_id(message, budget)?.is_some_and(|stored| stored.equals(id)) { found = Some(index); break; }
        }
        if let (Some(index), Some(target)) = (found, self.target.as_mut()) { target.index = index; }
        Ok(())
    }

    fn append_output(&mut self, role: MessageRole, data: &Text, budget: &Budget) -> Result<(), StageError> {
        let message = self.commit_fields().appended(role, data, budget)?;
        let index = messages(&self.conversation, budget)?.len();
        self.track_reroll(&message, index, budget)?;
        let data = Value::Text(data.copy(budget)?);
        let edit = Effect::Message(if self.streamed {
            MessageEdit::SetData { index: (self.history_start + index) as f64, data }
        } else {
            MessageEdit::Append { role, data, chat_id: self.generation_id.copy(budget)? }
        });
        self.share(&edit, budget)?;
        self.record(ResponseEffect::AppendMessage(message), budget)?;
        self.target = Some(Target { index, id: Some(self.generation_id.copy(budget)?) });
        Ok(())
    }

    /// `commitMessage(message)` on the owned target.
    fn commit_target(&mut self, message: Value, budget: &Budget) -> Result<(), StageError> {
        let index = self.target.as_ref().ok_or_else(|| invalid("response-target"))?.index;
        self.track_reroll(&message, index, budget)?;
        let current = &messages(&self.conversation, budget)?[index];
        let mut edits = Vec::new();
        if let Some(Value::Text(data)) = message.get(b"data", budget)? {
            if !matches!(current.get(b"data", budget)?, Some(Value::Text(stored)) if stored.equals(data)) {
                edits.push(Effect::Message(MessageEdit::SetData { index: (self.history_start + index) as f64, data: Value::Text(data.copy(budget)?) }));
            }
        }
        let role = message.get(b"role", budget)?;
        let same_role = matches!((role, current.get(b"role", budget)?), (Some(Value::Text(next)), Some(Value::Text(stored))) if next.equals(stored));
        if role.is_some() && !same_role {
            let role = if is_text(role, "user") { MessageRole::User } else { MessageRole::Char };
            edits.push(Effect::Message(MessageEdit::SetRole { index: (self.history_start + index) as f64, role }));
        }
        for edit in &edits { self.share(edit, budget)?; }
        let id = message_id(&message, budget)?.map(|id| id.copy(budget)).transpose()?;
        self.record(ResponseEffect::SetMessage { index, message }, budget)?;
        if let Some(target) = self.target.as_mut() { target.id = id; }
        Ok(())
    }

    fn track_reroll(&mut self, message: &Value, index: usize, budget: &Budget) -> Result<(), StageError> {
        let Some(recovery) = self.conversation.get(b"rerollRecovery", budget)? else { return Ok(()); };
        if let Some(recovery) = tracked_reroll(recovery, message, self.history_start + index, budget)? {
            let effect = Effect::ChatField { field: Text::from_str("rerollRecovery", budget)?, value: recovery };
            self.record(ResponseEffect::Conversation(effect), budget)?;
        }
        Ok(())
    }

    /// Feeds an output commit to the CBS of the current-chat pass and of later script runs.
    fn share(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.stages.text.apply(effect, budget)?;
        self.stages.scripts.apply(effect, budget)
    }

    fn record(&mut self, effect: ResponseEffect, budget: &Budget) -> Result<(), StageError> {
        conversation::apply_window_effect(&mut self.conversation, self.history_start, &effect, budget)?;
        self.pending.push(effect);
        self.progressed = true;
        Ok(())
    }
}
