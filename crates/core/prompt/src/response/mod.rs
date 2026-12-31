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
//! 2. `trimUntilPunctuation` when `removeIncompleteResponse` is on, then emotion or image inlays for each output.
//! 3. The commit: the first output is appended (or replaces the continued message); with two or more outputs each one
//!    becomes a response variant of it (`precomputedResponseVariants`). A multiline reply with no outputs commits
//!    nothing and keeps the last message as its output target (`legacyFallbackTarget`).
//!
//! A stream removes incomplete text from the cumulative snapshot before its single script pass. Continue prefixes
//! the snapshot with the original tail and updates only that row's data. The snapshot alone is the result.
//!
//! Then the current-chat pass parses every stored message with `runVar` ([`ResponseStages::text`]), the output trigger
//! runs ([`OutputTriggers`], `runTrigger(char, 'output')`), and the output message is found again by its `chatId`.
//! A stream applies inlays to that final message only.
//!
//! The stage answers the `@@repeat_back` conversation reads itself from the conversation as it stands. Every other
//! host request comes out of [`ResponseStage::start`] or [`ResponseStage::resume`]. Effects are delivered as a
//! `TriggerRunner` delivers them: [`ResponseStage::take_effects`] moves the undelivered prefix out (before answering a
//! host request, or after an error), and the outcome carries the rest. The owner applies them in order with
//! [`apply_effect`] before it answers a request, as TS commits each change before the next call.
//!
//! When buffered `processOutput` throws (a plugin hook that throws, a failed host call, a limit), the stage records the
//! trimmed raw text (`fallbackData`) and returns the error. After an inline image request, a later candidate's failure
//! keeps the completed answers. This includes a script run's `Unsupported` after a host
//! request or effect, which becomes `Invalid("<name>-after-host")`. Cancellation and adapter misuse have no fallback.
//! For a streamed script failure the owner retains its last processed publication.
//!
//! The declines are those of [`OutputScripts`] runs and of [`OutputTriggers::admit`], checked over the stored data
//! before the first host request and the first effect. Registered `pluginV2.chatOutput` listeners are the owner's: they
//! run after this stage.

mod conversation;
mod inline;
mod text;

pub use conversation::{history_repeat_back, apply_conversation_effect, apply_effect, preview_repeat_back_row, preview_repeat_back_source, tracked_reroll_placement, RerollPlacement};
pub(crate) use conversation::repeat_back_source;
use conversation::{edited_output, tracked_reroll, ReplacedOutput};
use inline::InlineImages;
pub use text::{auto_continue_tokens, inlay_emotion, risu_escape, trim_until_punctuation};

use crate::machine::{apply_character_effect, invalid};
use conversation::{length_after, message_id, messages, moves_messages, Commit};
use risunest_ir::budget::Charge;
use risunest_ir::chat::MessageRole;
use risunest_ir::clock::Clock;
use risunest_ir::history::{HistoryRef, Projection};
use risunest_records::history::History;
use risunest_ir::stage::{
    CbsConditions, ConversationRead, Effect, HostReply, HostRequest, MessageEdit, ScriptMode, ScriptOutput, ScriptRequest,
    ScriptRunner, StageError, Step, TextContext, TextProcessor, TriggerCbsVariables, TriggerMode, TriggerOutput,
    TriggerRequest, TriggerRunner,
};
use risunest_ir::writes::same_name;
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_records::root::{copy, is_text};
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
    /// `cumulative` is the provider text. `previous` is the full text visible to script CBS, initially
    /// the original tail for Continue or empty for an appended reply.
    Streamed { cumulative: Text, previous: Text },
    /// EOF without a single snapshot leaves the stream's initial row and runs no output scripts.
    EmptyStream,
}

/// What the stage reads from the settings.
#[derive(Debug, Default)]
pub struct ResponseSettings {
    pub remove_incomplete_response: bool,
}

#[derive(Debug)]
pub struct ResponseInput {
    /// The speaking character as stored (`currentChar`): the stage reads `inlayViewScreen`, `viewScreen`,
    /// `newGenData`, `triggerscript`, `firstMessage` and `alternateGreetings`; the owner builds the stages from the rest.
    pub character: Value,
    /// `getModuleTriggers()`.
    pub module_triggers: Vec<Value>,
    /// The selected chat with the physically loaded rows.
    pub conversation: Value,
    /// Absolute index of its first loaded row.
    pub history_start: usize,
    pub reply: Reply,
    pub continue_generation: bool,
    /// The send's `generationId`. A streamed Continue keeps the original message's `chatId`.
    pub generation_id: Text,
    /// `sayingCharacterId`.
    pub saying: Text,
    /// `generationInfo` and `promptInfo`, undefined for an owner that stores them itself.
    pub generation_info: Value,
    pub prompt_info: Value,
    /// Why each output ended, in their order. A stream has one.
    pub finish_reasons: Vec<Option<Text>>,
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
/// host-free scripts that write no other row. The caller discards the runtime if it requests a host or returns
/// another effect.
pub fn stream_snapshot(scripts: &mut dyn OutputScripts, cumulative: &Text, absolute_index: usize,
    remove_incomplete_response: bool, budget: &Budget) -> Result<Text, StageError> {
    stream_snapshot_text(stream_snapshot_run(scripts, cumulative, absolute_index, remove_incomplete_response, None, budget)?)
}

/// [`stream_snapshot`] for a caller that answers the run's host requests itself with `scripts.resume`, then passes
/// the last step to [`stream_snapshot_text`]. For Continue, `continue_base` is the original text at `absolute_index`.
pub fn stream_snapshot_run(scripts: &mut dyn OutputScripts, cumulative: &Text, absolute_index: usize,
    remove_incomplete_response: bool, continue_base: Option<&Text>, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
    let snapshot;
    let input = if remove_incomplete_response {
        snapshot = trim_until_punctuation(cumulative, budget)?;
        &snapshot
    } else { cumulative };
    let input = stream_input(continue_base, input, budget)?;
    let request = output_script_request(scripts, input, absolute_index as i64, absolute_index + 1)?;
    scripts.run(request, budget)
}

fn stream_input(base: Option<&Text>, snapshot: &Text, budget: &Budget) -> Result<Text, StageError> {
    Ok(match base {
        Some(base) => concat(base, snapshot, budget)?.trim(budget)?,
        None => snapshot.trim(budget)?,
    })
}

/// The preview text of a finished [`stream_snapshot_run`].
pub fn stream_snapshot_text(step: Step<ScriptOutput>) -> Result<Text, StageError> {
    match step {
        // An `@@inject` writes the output's own row, which the snapshot replaces.
        Step::Done(output) if output.effects.iter().all(|effect| matches!(effect, Effect::Message(MessageEdit::SetData { .. }))) =>
            Ok(output.text),
        Step::Done(_) => Err(invalid("stream-snapshot-effects")),
        Step::NeedsHost(_) => Err(invalid("stream-snapshot-host")),
    }
}

/// Normalizes a listener's writes against the visible window (including the stream slot, when present), each by the
/// messages the earlier ones left. A write to a message outside the window is dropped.
pub fn normalize_edits(effects: Vec<Effect>, history_start: usize, length: usize) -> Result<Vec<Effect>, StageError> {
    normalized(effects, true, history_start, length)
}

fn normalized(effects: Vec<Effect>, records: bool, history_start: usize, mut length: usize) -> Result<Vec<Effect>, StageError> {
    for effect in &effects { validate_edit(effect, records)?; }
    let mut kept = Vec::with_capacity(effects.len());
    for mut effect in effects {
        if let Effect::Message(edit) = &mut effect {
            if let MessageEdit::SetData { index, .. } | MessageEdit::SetRole { index, .. } = edit {
                let Some(position) = risunest_records::edits::window_at_index(*index, history_start, length) else { continue };
                *index = (history_start + position) as f64;
            }
            length = length_after(edit, history_start, length);
        }
        kept.push(effect);
    }
    Ok(kept)
}

fn validate_edit(effect: &Effect, records: bool) -> Result<(), StageError> {
    match effect {
        Effect::ChatVariable { .. } | Effect::Message(MessageEdit::SetData { data: Value::Text(_), .. } | MessageEdit::SetRole { .. }
            | MessageEdit::Cut { .. } | MessageEdit::Remove { .. } | MessageEdit::Append { .. } | MessageEdit::Insert { .. }
            | MessageEdit::Replace { .. }) => Ok(()),
        Effect::CharacterField { field, .. } | Effect::CharacterValue { field, .. } if records && ["name", "desc", "firstMessage", "backgroundHTML"].iter()
            .any(|name| field.equals_ascii(name.as_bytes())) => Ok(()),
        Effect::ChatField { field, .. } if records && field.equals_ascii(b"localLore") => Ok(()),
        _ => Err(invalid("response-edit-effect")),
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
    /// A character write made by an editOutput listener, before the trigger takes its copy of the character.
    fn apply_record(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> {
        Err(invalid("response-buffered-edit-effect"))
    }
    /// The response as the current-chat pass left it, for stages using an immutable history source.
    fn set_history(&mut self, _: HistoryRef) {}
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
    /// `None` runs no output trigger, for a send whose card and modules have none.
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
    /// `result`: the last buffered utterance (with `[Generating...]` for new images), or the last streamed
    /// snapshot after incomplete-sentence removal and before scripts.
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
    /// The message the response appended or continued, including a stream's initial row on empty EOF.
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
    Stale { result: Text, effects: Vec<ResponseEffect> },
}

/// The committed output message as the output trigger found it, for an owner that stores it before the trigger's edits.
#[derive(Debug)]
pub struct BeforeTrigger {
    pub message: Value,
    /// How many of the effects not yet taken were recorded before the trigger ran.
    pub effects: usize,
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

enum Inlay {
    Emotion,
    Images,
}

#[derive(Clone, Copy)]
enum InlayTarget {
    Candidate(usize),
    StreamRow(usize),
}

enum Phase {
    Ready,
    /// A script run of `output` waits for the host; `second` is the continue's run on the continued message.
    Script { output: usize, second: bool },
    Inline { target: InlayTarget, images: InlineImages },
    Trigger,
    Finished,
}

enum Event {
    Output,
    Script(Result<Step<ScriptOutput>, StageError>),
    Inline(Option<HostReply>),
    Trigger(Result<Step<TriggerOutput>, StageError>),
    Finish,
    Applied(usize, OutputTarget),
    Stale,
}

pub struct ResponseStage {
    character: Value,
    module_triggers: Vec<Value>,
    conversation: Value,
    history_start: usize,
    history: Option<History>,
    outputs: Vec<(MessageRole, Text)>,
    multiline: bool,
    streamed: bool,
    stream_previous: Option<Text>,
    /// The text of the streamed row before the last script run, until that row is in the conversation.
    stream_shown: Option<Text>,
    continue_generation: bool,
    generation_id: Text,
    saying: Text,
    generation_info: Value,
    prompt_info: Value,
    finish_reasons: Vec<Option<Text>>,
    settings: ResponseSettings,
    stages: ResponseStages,
    trigger: Option<Box<dyn TriggerRunner + Send>>,
    phase: Phase,
    pending: Vec<ResponseEffect>,
    /// A host request was answered or an effect recorded, after which a decline can no longer fall back to TS.
    progressed: bool,
    image_started: bool,
    next: usize,
    target: Option<Target>,
    /// The reply goes on from a row that someone edited.
    edited_target: bool,
    fallback: Option<Fallback>,
    /// `continueBaseData`.
    base: Option<Text>,
    /// `multilineRerolls`.
    variants: Vec<Text>,
    /// Only candidates with new image tags have distinct speech text, in output order.
    image_utterances: Vec<(usize, Text)>,
    result: Option<Text>,
    emotion_changed: bool,
    resend_chat: bool,
    deferred: Option<OwnedVec<Deferred>>,
    before_trigger: Option<BeforeTrigger>,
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

enum Row<'a> {
    Resident(&'a Value),
    Read(Value),
}

impl std::ops::Deref for Row<'_> {
    type Target = Value;
    fn deref(&self) -> &Value {
        match self { Row::Resident(value) => value, Row::Read(value) => value }
    }
}

impl Row<'_> {
    fn into_value(self, budget: &Budget) -> Result<Value, StageError> {
        match self { Row::Resident(value) => copy(value, budget), Row::Read(value) => Ok(value) }
    }
}

impl ResponseStage {
    /// Use the immutable messages of the response snapshot plus this stage's own ordered effects.
    pub fn with_history(mut self, source: HistoryRef) -> Self {
        self.history_start = source.floor();
        self.history = Some(History::new(source));
        self
    }

    /// A copy for a newly captured consumer. Edits still held by the trigger have not arrived here.
    pub fn history(&self, budget: &Budget) -> Result<Option<HistoryRef>, StageError> {
        self.history.as_ref().map(|history| history.as_source(budget)).transpose()
    }

    pub fn output_position(&self) -> Option<usize> {
        self.output_index().map(|index| self.history_start + index)
    }

    /// A refresh verified the stored reply on the same revision as the observed history.
    pub fn relocate_output(&mut self, index: usize) -> Result<(), StageError> {
        let target = self.target.as_mut().ok_or_else(|| invalid("response-target"))?;
        target.index = index.checked_sub(self.history_start).ok_or_else(|| invalid("response-target"))?;
        Ok(())
    }

    fn length(&self, budget: &Budget) -> Result<usize, StageError> {
        match &self.history {
            Some(history) => Ok(history.len() - self.history_start),
            None => Ok(messages(&self.conversation, budget)?.len()),
        }
    }

    fn message(&self, index: usize, budget: &Budget) -> Result<Row<'_>, StageError> {
        match &self.history {
            Some(history) => Ok(Row::Read(history.row(self.history_start + index, Projection::Full, budget)?)),
            None => messages(&self.conversation, budget)?.get(index).map(Row::Resident).ok_or_else(|| invalid("response-target")),
        }
    }

    /// Read only the response slot, without reconstructing the surrounding conversation.
    pub fn output_message(&self, budget: &Budget) -> Result<Option<Value>, StageError> {
        let Some(index) = self.output_index() else { return Ok(None) };
        if index >= self.length(budget)? { return Ok(None); }
        Ok(Some(self.message(index, budget)?.into_value(budget)?))
    }

    fn data(&self, index: usize, budget: &Budget) -> Result<Text, StageError> {
        match &self.history {
            Some(history) => {
                let data = history.row(self.history_start + index, Projection::Field("data"), budget)?;
                conversation::stored_text(Some(&data), budget)
            }
            None => conversation::stored_text(messages(&self.conversation, budget)?[index].get(b"data", budget)?, budget),
        }
    }

    fn id_matches(&self, index: usize, id: &Text, budget: &Budget) -> Result<bool, StageError> {
        match &self.history {
            Some(history) => Ok(matches!(history.row(self.history_start + index, Projection::Field("chatId"), budget)?,
                Value::Text(stored) if stored.equals(id))),
            None => Ok(message_id(&messages(&self.conversation, budget)?[index], budget)?.is_some_and(|stored| stored.equals(id))),
        }
    }

    fn locate(&self, id: &Text, unique: bool, budget: &Budget) -> Result<Option<usize>, StageError> {
        let mut found = None;
        for index in 0..self.length(budget)? {
            if !self.id_matches(index, id, budget)? { continue; }
            if !unique { return Ok(Some(index)); }
            if found.is_some() { return Ok(None); }
            found = Some(index);
        }
        Ok(found)
    }

    fn apply(&mut self, effect: &ResponseEffect, budget: &Budget) -> Result<(), StageError> {
        if let Some(history) = self.history.as_mut() {
            match effect {
                ResponseEffect::Conversation(Effect::Message(edit)) => return history.apply(edit, budget),
                ResponseEffect::AppendMessage(message) => return history.append_row(copy(message, budget)?, budget),
                ResponseEffect::SetMessage { index, message } => return history.set_row(self.history_start + index, copy(message, budget)?, budget),
                _ => {}
            }
        }
        conversation::apply_window_effect(&mut self.conversation, self.history_start, effect, budget)
    }

    pub fn new(input: ResponseInput, stages: ResponseStages) -> Self {
        let ResponseInput { character, module_triggers, conversation, history_start, reply, continue_generation, generation_id, saying,
            generation_info, prompt_info, finish_reasons, settings } = input;
        let streamed = matches!(reply, Reply::Streamed { .. } | Reply::EmptyStream);
        let (outputs, multiline, stream_previous) = match reply {
            Reply::EmptyStream => (Vec::new(), false, None),
            Reply::Success(text) => (vec![(MessageRole::Char, text)], false, None),
            Reply::Multiline(outputs) => (outputs, true, None),
            Reply::Streamed { cumulative, previous } => (vec![(MessageRole::Char, cumulative)], false, Some(previous)),
        };
        Self { character, module_triggers, conversation, history_start, history: None, outputs, multiline, continue_generation, generation_id, saying,
            streamed, stream_previous, stream_shown: None, generation_info, prompt_info, finish_reasons, settings, stages, trigger: None, phase: Phase::Ready, pending: Vec::new(),
            progressed: false, image_started: false, next: 0, target: None, edited_target: false, fallback: None, base: None, variants: Vec::new(),
            image_utterances: Vec::new(), result: None,
            emotion_changed: false, resend_chat: false, deferred: None, before_trigger: None }
    }

    pub fn start(&mut self, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        if !matches!(self.phase, Phase::Ready) { return Err(invalid("response-started")); }
        self.phase = Phase::Finished;
        self.admit(budget)?;
        if self.continue_generation && (self.streamed || !self.outputs.is_empty()) {
            let index = self.length(budget)? - 1;
            let message = self.message(index, budget)?;
            if message.object().is_none() { return self.drive(Event::Stale, budget); }
            let id = message_id(&message, budget)?.map(|id| id.copy(budget)).transpose()?;
            let edited = match &id { Some(id) => edited_output(&self.conversation, &message, id, budget)?, None => false };
            // Even empty EOF reaches the inlay pass with the original row.
            self.base = Some(conversation::stored_text(message.get(b"data", budget)?, budget)?);
            self.edited_target = edited;
            self.target = Some(Target { index, id });
        } else if self.streamed && self.outputs.is_empty() {
            let empty = Text::from_str("", budget)?;
            self.share_stream_slot(empty.copy(budget)?, budget)?;
            self.append_output(MessageRole::Char, &empty, budget)?;
            self.result = Some(empty);
        }
        if self.multiline && self.outputs.is_empty() {
            self.fallback = Some(match self.length(budget)?.checked_sub(1) {
                Some(index) => Fallback::Tail { index, id: message_id(&*self.message(index, budget)?, budget)?.map(|id| id.copy(budget)).transpose()? },
                None => Fallback::Empty,
            });
        }
        self.drive(Event::Output, budget)
    }

    pub fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        let served = !matches!(reply, HostReply::Unsupported(_) | HostReply::Cancelled);
        let event = match self.phase {
            Phase::Script { .. } => Event::Script(self.stages.scripts.resume(reply, budget)),
            Phase::Inline { .. } => Event::Inline(Some(reply)),
            Phase::Trigger => Event::Trigger(self.trigger.as_mut().expect("trigger").resume(reply, budget)),
            Phase::Ready | Phase::Finished => return Err(invalid("response-resume")),
        };
        self.progressed |= served;
        self.drive(event, budget)
    }

    /// Listener edits reach the response draft even if processing the edited text later throws.
    pub fn resume_buffered_edit(&mut self, reply: HostReply, budget: &Budget)
        -> Result<Step<ResponseOutcome>, StageError> {
        if self.streamed { return Err(invalid("response-buffered-edit")); }
        self.resume_edit(reply, false, budget)
    }

    /// Resumes a listener for an owner that also stores its character and local lorebook writes.
    pub fn resume_buffered_edit_with_records(&mut self, reply: HostReply, budget: &Budget)
        -> Result<Step<ResponseOutcome>, StageError> {
        if self.streamed { return Err(invalid("response-buffered-edit")); }
        self.resume_edit(reply, true, budget)
    }

    /// Mirror a variable that a plugin or another writer stored before the script resumes.
    pub fn apply_committed_variable(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if !matches!((&self.phase, effect), (Phase::Script { .. }, Effect::ChatVariable { .. })) { return Err(invalid("response-variable")); }
        self.progressed = true;
        self.share(effect, budget)?;
        apply_conversation_effect(&mut self.conversation, effect, budget)
    }

    /// What another writer stored while the output trigger waited, which the trigger reads from then on, as
    /// [`TriggerRunner::observe`] takes it, with the output in a message list. It is no effect of the reply, but a record
    /// that the reply wrote before has this value now.
    pub fn observe(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if !matches!(self.phase, Phase::Trigger) { return Err(invalid("response-observe")); }
        self.trigger.as_mut().ok_or_else(|| invalid("response-observe"))?.observe(effect, budget)?;
        if let Effect::GlobalVariables { own, .. } = effect {
            let own = copy(own, budget)?;
            return Ok(self.conversation.define(Text::from_str("GLGlobalVariables", budget)?, own, budget)?);
        }
        if let Effect::ObservedHistory { source } = effect {
            self.history_start = source.floor();
            self.history = Some(History::new(source.clone()));
            return Ok(());
        }
        // The trigger still holds its own edits.
        if matches!(effect, Effect::Message(edit) if !matches!(edit, MessageEdit::Replace { .. })) { return Ok(()); }
        self.take_over(effect, budget)?;
        if moves_messages(effect) { self.retarget(budget) } else { Ok(()) }
    }

    /// What another writer stored while an output script waited, as [`Self::observe`] takes it for the trigger, which reads
    /// it too. `shown` is unset for a persona that no macro reads.
    pub fn observe_script(&mut self, effect: &Effect, shown: bool, budget: &Budget) -> Result<(), StageError> {
        if matches!(effect, Effect::ChatVariable { .. }) { return self.apply_committed_variable(effect, budget); }
        if !matches!(self.phase, Phase::Script { .. }) { return Err(invalid("response-observe")); }
        if let Some(triggers) = self.stages.triggers.as_mut() { triggers.apply_record(effect, budget)?; }
        if shown { self.share(effect, budget)?; }
        self.take_over(effect, budget)
    }

    fn take_over(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if !matches!(effect, Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. }) {
            return apply_conversation_effect(&mut self.conversation, effect, budget);
        }
        if self.pending.iter().any(|own| matches!(own, ResponseEffect::Conversation(own) if same_name(own, effect))) {
            self.pending.push(ResponseEffect::Conversation(effect.copy(budget)?));
        }
        apply_character_effect(&mut self.character, effect, budget)
    }

    /// Whether the output trigger waits only to let others go on, and stores nothing.
    pub fn pauses_loop(&self) -> bool { self.trigger.as_ref().is_some_and(|runner| runner.pauses_loop()) }

    /// The writes the output trigger has not handed over.
    pub fn held(&self) -> Vec<&Effect> { self.trigger.as_ref().map(|runner| runner.held()).unwrap_or_default() }

    /// The streamed output replaces edits to its own slot, including the existing tail on Continue.
    pub fn resume_stream_edit(&mut self, reply: HostReply, budget: &Budget)
        -> Result<Step<ResponseOutcome>, StageError> {
        if !self.streamed { return Err(invalid("response-stream-edit")); }
        self.resume_edit(reply, true, budget)
    }

    fn resume_edit(&mut self, mut reply: HostReply, records: bool, budget: &Budget) -> Result<Step<ResponseOutcome>, StageError> {
        if !matches!(self.phase, Phase::Script { .. }) { return Err(invalid("response-edit")); }
        if let HostReply::Lua(reply) = &mut reply {
            let slot = self.streamed && !self.continue_generation && self.target.is_none();
            let length = self.length(budget)? + usize::from(slot);
            for effect in normalized(std::mem::take(&mut reply.effects), records, self.history_start, length)? {
                if matches!(effect, Effect::CharacterField { .. }) {
                    apply_character_effect(&mut self.character, &effect, budget)?;
                    if let Some(triggers) = self.stages.triggers.as_mut() {
                        triggers.apply_record(&effect, budget)?;
                    }
                }
                // The other edits count the streamed row among the messages.
                if self.streamed && matches!(&effect, Effect::Message(edit) if !matches!(edit, MessageEdit::SetData { .. })) {
                    if let Some(shown) = self.stream_shown.take() { self.append_row(MessageRole::Char, &shown, budget)?; }
                }
                self.share(&effect, budget)?;
                if self.streamed {
                    let row = match &self.target {
                        Some(target) => self.owned(budget)?.then_some(target.index),
                        None => Some(self.length(budget)?),
                    };
                    if matches!((&effect, row), (Effect::Message(MessageEdit::SetData { index, .. }), Some(row))
                        if *index == (self.history_start + row) as f64) { continue; }
                }
                self.record_edit(effect, budget)?;
            }
        }
        self.resume(reply, budget)
    }

    /// Lets the next listener see earlier edits without draining the effects owed to storage.
    pub fn pending_effects(&self) -> &[ResponseEffect] { &self.pending }

    /// Moves the recorded, undelivered effects out.
    pub fn take_effects(&mut self) -> Vec<ResponseEffect> { std::mem::take(&mut self.pending) }

    /// The character after editOutput listeners, before the output trigger's draft.
    pub fn character(&self) -> &Value { &self.character }

    /// The conversation with every effect recorded so far applied.
    pub fn conversation(&self) -> &Value { &self.conversation }

    /// Resolved buffered outputs in order, including those reached before a later step failed.
    pub fn buffered_results(&self) -> &[Text] { &self.variants }

    /// Speech and progress text for an index in [`Self::buffered_results`].
    pub fn buffered_utterance(&self, index: usize) -> &Text {
        match self.image_utterances.binary_search_by_key(&index, |(at, _)| *at) {
            Ok(at) => &self.image_utterances[at].1,
            Err(_) => &self.variants[index],
        }
    }

    /// The stored text and response variants of a buffered reply that has to be kept at this wait, `None` for no
    /// outputs. `input` is the text the waiting script got. Outputs that have not run yet stay as received.
    pub fn buffered_progress(&self, input: Option<&Text>, budget: &Budget) -> Result<Option<(Text, Vec<Text>)>, StageError> {
        let mut texts = Vec::with_capacity(self.outputs.len());
        for index in 0..self.outputs.len() {
            texts.push(match (&self.phase, input) {
                _ if index < self.variants.len() => self.variants[index].copy(budget)?,
                // The first run of a Continue sees only the new text.
                (Phase::Script { output, second }, Some(input)) if *output == index && (*second || !self.continues(index)) => input.copy(budget)?,
                (Phase::Inline { target: InlayTarget::Candidate(waiting), images }, _) if *waiting == index => images.partial(budget)?,
                _ => self.received(index, budget)?,
            });
        }
        let Some(first) = texts.first() else { return Ok(None) };
        // Listeners can have edited the stored first output.
        let row = if self.variants.is_empty() || !self.owned(budget)? { None } else { Some(self.target_message(budget)?) };
        let stored = row.as_ref().map(|row| row.get(b"data", budget)).transpose()?.flatten();
        let text = match stored { Some(Value::Text(stored)) => stored.copy(budget)?, _ => first.copy(budget)? };
        if texts.len() == 1 { texts.clear(); }
        Ok(Some((text, texts)))
    }

    /// The parsed reply is available even if the trigger failed before its first host request.
    pub fn output_trigger_started(&self) -> bool { self.trigger.is_some() }

    /// `None` until the output trigger runs, and for a reply without outputs.
    pub fn before_trigger(&self) -> Option<&BeforeTrigger> { self.before_trigger.as_ref() }

    /// The committed output's index in [`Self::conversation`], where the output trigger left it.
    pub fn output_index(&self) -> Option<usize> { self.target.as_ref().map(|target| target.index) }

    /// The active inline image wait as (streamed, candidate index). Output triggers can also request images.
    pub fn inline_wait(&self) -> Option<(bool, usize)> {
        match self.phase {
            Phase::Inline { target: InlayTarget::Candidate(index), .. } => Some((false, index)),
            Phase::Inline { target: InlayTarget::StreamRow(_), .. } => Some((true, 0)),
            _ => None,
        }
    }

    /// Retain completed images and the unprocessed text if the owner stops at this wait.
    pub fn inline_partial(&self, budget: &Budget) -> Result<Text, StageError> {
        let Phase::Inline { images, .. } = &self.phase else { return Err(invalid("response-inline")) };
        images.partial(budget)
    }

    /// The same text for display: the page never sees the tag or the prompt of an image it is still waiting for.
    pub fn inline_shown(&self, budget: &Budget) -> Result<Text, StageError> {
        let Phase::Inline { images, .. } = &self.phase else { return Err(invalid("response-inline")) };
        images.shown(budget)
    }

    fn admit(&mut self, budget: &Budget) -> Result<(), StageError> {
        if !matches!(self.character, Value::Object(_)) { return Err(invalid("character")); }
        let length = self.length(budget)?;
        if self.output_trigger(budget)? {
            if let Some(triggers) = self.stages.triggers.as_mut() {
                triggers.admit(&self.character, &self.conversation, &self.module_triggers, budget)?;
            }
        }
        let outputs = self.streamed || !self.outputs.is_empty();
        // Streams capture the target before the first read, buffered replies only on the first output.
        if self.continue_generation && length == 0 && outputs { return Err(invalid("continue-empty-conversation")); }
        Ok(())
    }

    fn inlay(&self, budget: &Budget) -> Result<Option<Inlay>, StageError> {
        if !self.character.get(b"inlayViewScreen", budget)?.is_some_and(Value::truthy) { return Ok(None); }
        let screen = self.character.get(b"viewScreen", budget)?;
        Ok(if is_text(screen, "emotion") { Some(Inlay::Emotion) } else if is_text(screen, "imggen") { Some(Inlay::Images) } else { None })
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
                        let reply = if self.streamed && self.target.is_none() {
                            match &self.history {
                                Some(history) => history_repeat_back(&self.conversation, &self.character, history, None, budget)?.1,
                                None => preview_repeat_back_row(&self.conversation, &self.character, false, budget)?.1,
                            }
                        } else {
                            // A stream and the second run of a continue follow the reply's own message.
                            let follows = self.streamed || matches!(self.phase, Phase::Script { second: true, .. });
                            let at = match &self.target {
                                Some(target) if follows && self.owned(budget)? => target.index as i64,
                                _ => chat_index - self.history_start as i64,
                            };
                            match &self.history {
                                Some(history) => history_repeat_back(&self.conversation, &self.character, history, Some(at), budget)?.1,
                                None => repeat_back_source(&self.conversation, &self.character, None, at, budget)?.1,
                            }
                        };
                        Event::Script(self.stages.scripts.resume(reply, budget))
                    }
                    Ok(Step::NeedsHost(request)) => return Ok(Step::NeedsHost(request)),
                    Ok(Step::Done(output)) => self.script_done(output, budget)?,
                    Err(error) => return Err(self.script_failed(error, budget)),
                },
                Event::Inline(reply) => {
                    let Phase::Inline { target, ref mut images } = self.phase else { return Err(invalid("response-inline")) };
                    let first = reply.is_none();
                    match images.advance(&self.character, reply, budget)? {
                        Step::NeedsHost(request) => {
                            if let (true, InlayTarget::Candidate(index)) = (first, target) {
                                self.image_utterances.push((index, images.utterance(budget)?));
                            }
                            self.image_started = true;
                            self.progressed = true;
                            return Ok(Step::NeedsHost(request));
                        }
                        Step::Done(data) => {
                            self.phase = Phase::Finished;
                            self.inlay_done(target, data, budget)?
                        }
                    }
                }
                Event::Trigger(step) => {
                    let step = step.and_then(|step| { self.drain_trigger(budget)?; Ok(step) });
                    match step {
                        Ok(Step::NeedsHost(request)) => return Ok(Step::NeedsHost(request)),
                        Ok(Step::Done(output)) => {
                            for effect in output.effects {
                                self.record_edit(effect, budget)?;
                            }
                            self.resend_chat = output.send_ai_prompt;
                            Event::Finish
                        }
                        Err(error) => {
                            let _ = self.drain_trigger(budget);
                            return Err(error);
                        }
                    }
                }
                Event::Finish => self.finish(budget)?,
                Event::Applied(output, target) => {
                    let result = match self.result.take() { Some(result) => result, None => Text::from_str("", budget)? };
                    return Ok(Step::Done(ResponseOutcome::Applied(ResponseApplied {
                        result, emotion_changed: self.emotion_changed, resend_chat: self.resend_chat, output, target, effects: self.take_effects(),
                        deferred: self.deferred.take().expect("current-chat pass"),
                    })));
                }
                Event::Stale => {
                    let result = match self.result.take() { Some(result) => result, None => Text::from_str("", budget)? };
                    return Ok(Step::Done(ResponseOutcome::Stale { result, effects: self.take_effects() }));
                }
            };
        }
    }

    fn share_stream_slot(&mut self, previous: Text, budget: &Budget) -> Result<(), StageError> {
        self.share(&Effect::Message(MessageEdit::Append { role: MessageRole::Char, data: Value::Text(previous),
            chat_id: self.generation_id.copy(budget)? }), budget)
    }

    fn begin_output(&mut self, budget: &Budget) -> Result<Event, StageError> {
        let output = self.next;
        let length = self.length(budget)?;
        if let Some(previous) = self.stream_previous.take() {
            let raw = &self.outputs[0].1;
            let snapshot = if self.settings.remove_incomplete_response { trim_until_punctuation(raw, budget)? } else { raw.copy(budget)? };
            let input = stream_input(self.base.as_ref(), &snapshot, budget)?;
            self.result = Some(snapshot);
            let index = if let Some(target) = &self.target {
                let index = self.history_start + target.index;
                self.share(&Effect::Message(MessageEdit::SetData { index: index as f64, data: Value::Text(previous) }), budget)?;
                index
            } else {
                self.stream_shown = Some(previous.copy(budget)?);
                self.share_stream_slot(previous, budget)?;
                self.history_start + length
            };
            return self.run_script(output, false, input, index as i64, budget);
        }
        let input = self.outputs[output].1.trim(budget)?;
        self.run_script(output, false, input, (self.history_start + length) as i64, budget)
    }

    /// Only the run's own errors are `processOutput` throws: the stage's are returned without the fallback commit.
    fn run_script(&mut self, output: usize, second: bool, input: Text, chat_index: i64, budget: &Budget) -> Result<Event, StageError> {
        let count = self.length(budget)?;
        let request = output_script_request(self.stages.scripts.as_mut(), input, chat_index,
            self.history_start + count + usize::from(self.streamed && !self.continue_generation))?;
        self.phase = Phase::Script { output, second };
        Ok(Event::Script(self.stages.scripts.run(request, budget)))
    }

    /// A finished script run: its effects, then the continue's second run, or the output's commit.
    fn script_done(&mut self, output: ScriptOutput, budget: &Budget) -> Result<Event, StageError> {
        let Phase::Script { output: index, second } = self.phase else { return Err(invalid("response-script")) };
        let ScriptOutput { text, emotion_changed, effects } = output;
        for effect in effects {
            self.stages.text.apply(&effect, budget)?;
            if self.replaces_write(index, &effect, budget)? { continue; }
            self.record_edit(effect, budget)?;
        }
        for emotion in self.stages.scripts.take_emotions(budget)? { self.record(ResponseEffect::Emotion(emotion), budget)?; }
        let continuing = index == 0 && self.continue_generation;
        if continuing && !self.streamed && !second {
            if !self.owned(budget)? { return Ok(Event::Stale); }
            let target = self.target.as_ref().expect("continued message").index;
            let input = concat(self.base.as_ref().expect("base"), &self.outputs[0].1, budget)?.trim(budget)?;
            return self.run_script(0, true, input, (self.history_start + target) as i64, budget);
        }
        self.emotion_changed = emotion_changed;
        if self.streamed { return self.commit_output(index, text, budget); }
        let data = if self.settings.remove_incomplete_response { trim_until_punctuation(&text, budget)? } else { text };
        match self.inlay(budget)? {
            Some(mode) => self.begin_inlay(mode, InlayTarget::Candidate(index), data, budget),
            None => self.commit_output(index, data, budget),
        }
    }

    /// Whether an `@@inject` of this output's scripts wrote the row that the output's commit replaces.
    fn replaces_write(&self, output: usize, effect: &Effect, budget: &Budget) -> Result<bool, StageError> {
        let Effect::Message(MessageEdit::SetData { index, .. }) = effect else { return Ok(false) };
        let row = match &self.target {
            Some(target) if self.continues(output) => target.index,
            _ if self.streamed => self.length(budget)?,
            _ => return Ok(false),
        };
        Ok(*index == (self.history_start + row) as f64)
    }

    fn begin_inlay(&mut self, mode: Inlay, target: InlayTarget, data: Text, budget: &Budget) -> Result<Event, StageError> {
        match mode {
            Inlay::Emotion => self.inlay_done(target, inlay_emotion(&data, budget)?, budget),
            Inlay::Images => {
                if matches!(target, InlayTarget::Candidate(_)) && self.target.is_some() && !self.owned(budget)? {
                    return Ok(Event::Stale);
                }
                // Skip complete tags left by Stop, but allow a split tag to finish in the reply.
                // Only a Continue that ran output scripts trimmed the joined input.
                let unchanged = match (target, &self.base) {
                    (InlayTarget::Candidate(0) | InlayTarget::StreamRow(_), Some(base)) => {
                        budget.work(base.len_units())?;
                        let trimmed = !self.outputs.is_empty();
                        base.units().skip_while(|&unit| trimmed && risunest_ir::text::is_whitespace(unit))
                            .zip(data.units()).take_while(|(left, right)| left == right).count()
                    }
                    _ => 0,
                };
                self.phase = Phase::Inline { target, images: InlineImages::new(data, unchanged, budget)? };
                Ok(Event::Inline(None))
            }
        }
    }

    fn inlay_done(&mut self, target: InlayTarget, data: Text, budget: &Budget) -> Result<Event, StageError> {
        let output = match target {
            InlayTarget::Candidate(index) => return self.commit_output(index, data, budget),
            InlayTarget::StreamRow(output) => output,
        };
        let row = self.message(output, budget)?;
        if matches!(row.get(b"data", budget)?, Some(Value::Text(stored)) if !stored.equals(&data)) {
            let edit = Effect::Message(MessageEdit::SetData { index: (self.history_start + output) as f64, data: Value::Text(data) });
            self.record(ResponseEffect::Conversation(edit), budget)?;
        }
        Ok(Event::Applied(output, OutputTarget::Committed))
    }

    fn commit_output(&mut self, index: usize, data: Text, budget: &Budget) -> Result<Event, StageError> {
        if index == 0 && (self.continue_generation || self.target.is_some()) {
            if !self.owned(budget)? { return Ok(Event::Stale); }
            let current = self.target_message(budget)?;
            let message = if self.streamed { self.commit_fields().extended(&current, &data, budget)? }
                else { self.commit_fields().continued(&current, &data, budget)? };
            self.commit_target(message, budget)?;
        } else if index == 0 {
            let role = self.outputs[0].0;
            self.append_output(role, &data, budget)?;
        }
        if !self.streamed {
            self.variants.push(data);
            if index + 1 == self.outputs.len() {
                self.result = Some(self.buffered_utterance(index).copy(budget)?);
            }
        }
        self.next = index + 1;
        Ok(Event::Output)
    }

    /// The stream owner already holds the last processed snapshot.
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

    fn continues(&self, output: usize) -> bool { output == 0 && self.continue_generation }

    /// An output before its scripts, with the text it continues.
    fn received(&self, output: usize, budget: &Budget) -> Result<Text, StageError> {
        let raw = &self.outputs[output].1;
        Ok(match self.base.as_ref().filter(|_| self.continues(output)) {
            Some(base) => concat(base, raw, budget)?.trim(budget)?,
            None => raw.trim(budget)?,
        })
    }

    fn commit_fallback(&mut self, output: usize, budget: &Budget) -> Result<(), StageError> {
        // Never replace a paid primary with the raw text of a later, failed candidate.
        if output > 0 && self.image_started { return self.commit_variants(budget); }
        let fallback = self.received(output, budget)?;
        if self.continues(output) {
            if self.owned(budget)? {
                let message = self.commit_fields().continued(&*self.target_message(budget)?, &fallback, budget)?;
                self.commit_target(message, budget)?;
            }
        } else if output == 0 {
            let role = self.outputs[0].0;
            self.append_output(role, &fallback, budget)?;
        } else if self.owned(budget)? {
            // `outputTarget.commitData(fallbackData)` on the first output's message.
            let message = conversation::with_data(&*self.target_message(budget)?, &fallback, budget)?;
            self.commit_target(message, budget)?;
        }
        Ok(())
    }

    fn commit_variants(&mut self, budget: &Budget) -> Result<(), StageError> {
        if self.variants.len() > 1 && self.owned(budget)? {
            let mut message = conversation::with_variants(&*self.target_message(budget)?, &self.variants, budget)?;
            if !matches!(self.generation_info, Value::Undefined) {
                conversation::inform_variants(&mut message, &self.generation_info, &self.finish_reasons, budget)?;
            }
            self.commit_target(message, budget)?;
        }
        Ok(())
    }

    /// The response variants, then the current-chat pass and the output trigger.
    fn after_outputs(&mut self, budget: &Budget) -> Result<Event, StageError> {
        self.commit_variants(budget)?;
        if self.target.is_some() && !self.owned(budget)? { return Ok(Event::Stale); }
        self.deferred = Some(self.current_chat_pass(budget)?);
        // `getOutputTarget()?.refresh()`: the fallback target is found again after the pass, whose writes stay.
        if self.fallback.is_some() && !self.fallback_owned(budget)? { return Ok(Event::Stale); }
        if !self.output_trigger(budget)? { return Ok(Event::Finish); }
        let Some(triggers) = self.stages.triggers.as_mut() else { return Ok(Event::Finish) };
        if let Some(history) = &self.history { triggers.set_history(history.as_source(budget)?); }
        let mut runner = triggers.runner(&self.conversation, budget)?;
        if self.target.is_some() {
            self.before_trigger = Some(BeforeTrigger { message: self.target_message(budget)?.into_value(budget)?, effects: self.pending.len() });
        }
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
        let length = self.length(budget)?;
        let mut next = 0;
        let mut inspect_until = 0;
        let mut mixed = false;
        while next < length {
            budget.check()?;
            if let Some(history) = &self.history {
                let at = self.history_start + next;
                if next >= inspect_until {
                    let range = at..self.history_start + length;
                    let span = history.span(range.clone(), budget)?;
                    if span.end <= range.start || span.end > range.end { return Err(invalid("history-range")); }
                    inspect_until = span.end - self.history_start;
                    if span.parse_identity { next = inspect_until; continue; }
                    mixed = inspect_until > next + 1;
                }
                // A span of several messages tells only that one of them needs the pass.
                if mixed && history.span(at..at + 1, budget)?.parse_identity { next += 1; continue; }
            }
            let index = next;
            next += 1;
            let data = self.data(index, budget)?;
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
        for effect in effects { self.record_edit(effect, budget)?; }
        Ok(())
    }

    /// Records an edit of a script or the output trigger, and follows the output message through it.
    fn record_edit(&mut self, effect: Effect, budget: &Budget) -> Result<(), StageError> {
        let moves = moves_messages(&effect);
        if !(self.streamed && self.continue_generation) {
            self.record(ResponseEffect::Conversation(effect), budget)?;
            return if moves { self.retarget(budget) } else { Ok(()) };
        }
        if moves {
            let length = self.length(budget)?;
            if let (Effect::Message(edit), Some(target)) = (&effect, self.target.as_mut()) {
                match conversation::moved_index(edit, target.index, target.id.as_ref(), self.history_start, length, budget)? {
                    Some(index) => target.index = index,
                    None => self.target = None,
                }
            }
        }
        self.record(ResponseEffect::Conversation(effect), budget)
    }

    /// A streamed Continue keeps its owned slot because imported rows can share a `chatId`. Other outputs are
    /// found again by id (`recaptureGenerationConversationOperation`). The fallback target is
    /// only checked for ownership after the trigger (`hasOutputOwnership()`), which follows the tail by its `chatId`.
    fn finish(&mut self, budget: &Budget) -> Result<Event, StageError> {
        let mut output = None;
        let mut target = OutputTarget::Committed;
        if self.fallback.is_some() {
            if self.fallback_owned(budget)? {
                (output, target) = match &self.fallback {
                    Some(Fallback::Tail { index, .. }) => (Some(*index), OutputTarget::Tail),
                    _ => (Some(self.length(budget)?), OutputTarget::Empty),
                };
            }
        } else if let Some(Target { index, id: Some(id) }) = &self.target {
            if self.streamed && self.continue_generation {
                output = self.owned(budget)?.then_some(*index);
            } else {
                output = self.locate(id, false, budget)?;
            }
        }
        let Some(output) = output else { return Ok(Event::Stale) };
        if let Some(target) = self.target.as_mut() { target.index = output; }
        if self.streamed {
            if let Some(mode) = self.inlay(budget)? {
                let row = self.message(output, budget)?;
                let data = conversation::stored_text(row.get(b"data", budget)?, budget)?;
                return self.begin_inlay(mode, InlayTarget::StreamRow(output), data, budget);
            }
        }
        Ok(Event::Applied(output, target))
    }

    /// `refresh()` and `isOwned()` of the fallback target as an active conversation session answers them: the tail is
    /// the one message with its `chatId`, which it must have; the empty target holds while the conversation has no
    /// message.
    fn fallback_owned(&mut self, budget: &Budget) -> Result<bool, StageError> {
        match &self.fallback {
            Some(Fallback::Tail { id: Some(id), .. }) => {
                let Some(at) = self.locate(id, true, budget)? else { return Ok(false) };
                if let Some(Fallback::Tail { index, .. }) = self.fallback.as_mut() { *index = at; }
                Ok(true)
            }
            Some(Fallback::Tail { id: None, .. }) => Ok(false),
            Some(Fallback::Empty) => Ok(self.length(budget)? == 0),
            None => Err(invalid("response-fallback")),
        }
    }

    fn commit_fields(&self) -> Commit<'_> {
        Commit { saying: &self.saying, time: self.stages.clock.now_ms(), generation_info: &self.generation_info,
            finish_reason: self.finish_reasons.first().and_then(Option::as_ref), prompt_info: &self.prompt_info, chat_id: &self.generation_id }
    }

    fn target_message(&self, budget: &Budget) -> Result<Row<'_>, StageError> {
        let index = self.target.as_ref().ok_or_else(|| invalid("response-target"))?.index;
        self.message(index, budget)
    }

    /// `isOwned()`: the message at the target's index still has the target's `chatId`.
    fn owned(&self, budget: &Budget) -> Result<bool, StageError> {
        let Some(target) = &self.target else { return Ok(false) };
        if target.index >= self.length(budget)? { return Ok(false); }
        let message = self.message(target.index, budget)?;
        if message.object().is_none() { return Ok(false); }
        Ok(match (message_id(&message, budget)?, &target.id) {
            (Some(stored), Some(id)) => stored.equals(id),
            (None, None) => true,
            _ => false,
        })
    }

    /// After an edit that moves messages, the target is the first message with its id.
    fn retarget(&mut self, budget: &Budget) -> Result<(), StageError> {
        let Some(Target { id: Some(id), .. }) = &self.target else { return Ok(()) };
        let found = self.locate(id, false, budget)?;
        if let (Some(index), Some(target)) = (found, self.target.as_mut()) { target.index = index; }
        Ok(())
    }

    fn append_output(&mut self, role: MessageRole, data: &Text, budget: &Budget) -> Result<(), StageError> {
        let index = self.length(budget)?;
        let text = Value::Text(data.copy(budget)?);
        let edit = Effect::Message(if self.streamed {
            MessageEdit::SetData { index: (self.history_start + index) as f64, data: text }
        } else {
            MessageEdit::Append { role, data: text, chat_id: self.generation_id.copy(budget)? }
        });
        self.share(&edit, budget)?;
        self.append_row(role, data, budget)
    }

    /// The appended output message, which the scripts already see.
    fn append_row(&mut self, role: MessageRole, data: &Text, budget: &Budget) -> Result<(), StageError> {
        let message = self.commit_fields().appended(role, data, budget)?;
        let index = self.length(budget)?;
        self.track_reroll(&message, index, false, budget)?;
        self.record(ResponseEffect::AppendMessage(message), budget)?;
        self.target = Some(Target { index, id: Some(self.generation_id.copy(budget)?) });
        Ok(())
    }

    /// `commitMessage(message)` on the owned target.
    fn commit_target(&mut self, message: Value, budget: &Budget) -> Result<(), StageError> {
        let index = self.target.as_ref().ok_or_else(|| invalid("response-target"))?.index;
        self.track_reroll(&message, index, true, budget)?;
        let current = self.message(index, budget)?;
        let mut edits = Vec::new();
        if let Some(Value::Text(data)) = message.get(b"data", budget)? {
            // A stream's CBS slot holds the previous publication even if the final data equals the original.
            if self.streamed || !matches!(current.get(b"data", budget)?, Some(Value::Text(stored)) if stored.equals(data)) {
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

    fn track_reroll(&mut self, message: &Value, index: usize, replaces: bool, budget: &Budget) -> Result<(), StageError> {
        let Some(recovery) = self.conversation.get(b"rerollRecovery", budget)? else { return Ok(()); };
        let replaced = self.target.as_ref().filter(|_| replaces).and_then(|target| target.id.as_ref())
            .map(|id| ReplacedOutput { id, edited: self.edited_target });
        if let Some(recovery) = tracked_reroll(recovery, message, self.history_start + index, replaced, budget)? {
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
        self.apply(&effect, budget)?;
        self.pending.push(effect);
        self.progressed = true;
        Ok(())
    }
}
