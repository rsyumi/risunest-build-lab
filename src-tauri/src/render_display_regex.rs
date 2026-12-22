//! The editdisplay pass over stored scripts. A bounded projection or detached reply uses DisplayScripts.
//! LiveDisplayScripts owns the selected conversation and yields the Lua listeners and plugin hooks to the caller.

use crate::render_display::WireText;
use crate::render_display_cbs::{complete_history, DisplayCbs, DisplayHost, DisplayPrepared, DisplayRecords, DisplayRow};
use crate::script_records;
use risunest_ir::rng::{OsEntropy, Rng};
use risunest_ir::stage::{CbsConditions, ConversationRead, Effect, HostReply, HostRequest, ScriptMode, ScriptOutput, ScriptRequest,
    ScriptRunner, StageError, Step, TextContext, TextOutput, TextProcessor, TokenCounter, TokenInput, TriggerCbsVariables, TriggerMode,
    TriggerRequest, TriggerRunner};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::edits::apply_conversation_effect;
use risunest_records::modules::SelectedModules;
use risunest_records::root::{copy, is_text, Root};
use risunest_records::{preset::Preset, settings::Settings};
use risunest_regex::cache::ResultLimits;
use risunest_regex::directives;
use risunest_regex::engine::JsPatternEngine;
use risunest_regex::runner::{Runner, ScriptRunnerConfig};
use risunest_regex::script;
use risunest_render::StyleOutcome;
use risunest_triggers::{input::{RandomIds, TriggerInput}, runner::TriggerRun};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// The WebView state the pass reads besides the stored records, sampled by the request.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DisplayScriptHost {
    /// `isStartupExcluded('regex', getStartupExclusions())`: only the character's scripts run.
    pub(crate) regex_excluded: bool,
    /// `isDisplayRecoveryMarked` for the conversation: no script runs, and CBS still parses the text.
    pub(crate) display_recovery: bool,
    /// `pluginV2.editdisplay.size`.
    pub(crate) plugin_edit_display: usize,
}

/// The row a pass renders, with the projection the chat screen gives it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DisplayScriptRow<'a> {
    /// The stored message at this index (`createChatParserHistoryProjection`).
    Stored(usize),
    /// The greeting before the first message (`acquireConversationStart`).
    Greeting,
    /// The live reply after the stored messages (`resolveTransientTail`), which the projection reads as one more row.
    /// An `@@inject` there writes through the state proxy of the forked context, so no history read of the pass or of
    /// its style pass sees it.
    Transient(&'a Value),
}

#[derive(Debug)]
pub(crate) struct DisplayScriptOutput {
    pub(crate) text: Text,
    /// Unpublished regex writes, in order. The live processor has already seen them.
    pub(crate) effects: Vec<Effect>,
    /// `(name, image)` of each `@@emo` match in order: the entries `recordScriptEmotion` adds for the character.
    pub(crate) emotions: Vec<(Text, Text)>,
    reads: Vec<WireText>,
    untracked: bool,
}

fn finish<P: TextProcessor>(runner: &Runner<P>, output: ScriptOutput, budget: &Budget) -> Result<DisplayScriptOutput, StageError> {
    let mut emotions = Vec::new();
    for event in &runner.report().emotions {
        if let Some(image) = &event.image { emotions.push((event.name.copy(budget)?, image.copy(budget)?)); }
    }
    Ok(DisplayScriptOutput { text: output.text, effects: output.effects, emotions, reads: Vec::new(), untracked: false })
}

fn starts_with(value: &[u16], prefix: &str) -> bool {
    let prefix: Vec<u16> = prefix.encode_utf16().collect();
    value.starts_with(&prefix)
}

struct Dependencies {
    names: Vec<&'static str>,
    display_trigger: bool,
}

/// `collectLiveChatParserUnsafeDependencies` (`src/ts/selectedConversationLiveParserProjection.ts`) over what the chat
/// screen feeds it, with its names and order: `lua` for a trigger of the character or a selected module whose first
/// effect is `triggerlua`, `display-trigger` for one of type `display`, `plugin-v2` for the request's `editdisplay`
/// plugin hook count, then `inject` and `repeat-back` for an `editdisplay` plan entry of the preset, character and
/// module scripts that injects or repeats back, read without the startup exclusion as TypeScript reads them.
fn live_dependencies(input: &PromptInput, modules: &SelectedModules, plugin_edit_display: usize, budget: &Budget)
    -> Result<Dependencies, StageError> {
    let mut triggers = Vec::new();
    if let Some(list) = input.character.get(b"triggerscript", budget)? { triggers.extend(list.stored_list().iter()); }
    for module in modules.records() {
        if let Some(list) = module.get(b"trigger", budget)? { triggers.extend(list.stored_list().iter()); }
    }
    let (mut lua, mut display, mut display_trigger) = (false, false, false);
    for trigger in triggers {
        budget.work(1)?;
        let effects = trigger.get(b"effect", budget)?.and_then(Value::array).unwrap_or_default();
        let first = effects.first().map(|effect| effect.get(b"type", budget)).transpose()?.flatten();
        let listener = is_text(first, "triggerlua");
        let any_mode = listener || is_text(first, "triggercode");
        let selected = is_text(trigger.get(b"type", budget)?, "display");
        lua |= listener;
        display |= selected;
        // The display interpreter skips the listener itself. The page tracks the listener's variable reads.
        if selected || any_mode {
            let conditions = trigger.get(b"conditions", budget)?.and_then(Value::array).unwrap_or_default();
            display_trigger |= !conditions.is_empty() || effects.len() > usize::from(any_mode);
        }
    }
    let mut dependencies = Vec::new();
    if lua { dependencies.push("lua"); }
    if display { dependencies.push("display-trigger"); }
    if plugin_edit_display > 0 { dependencies.push("plugin-v2"); }
    let scripts = script_records::stored_scripts(input, modules, false, budget)?;
    let plan = script::plan(&scripts, ScriptMode::EditDisplay, budget)?;
    if plan.iter().any(|entry| entry.has_action("inject") || starts_with(&entry.replacement, "@@inject")) {
        dependencies.push("inject");
    }
    if plan.iter().any(|entry| directives::repeats_back(entry, 0)) { dependencies.push("repeat-back"); }
    Ok(Dependencies { names: dependencies, display_trigger })
}

/// The CBS of one row's pass: the display CBS context over the conversation as the row's projection holds it.
struct DisplayText<R> {
    cbs: DisplayCbs<R>,
    /// The stored messages, then the transient reply during its pass.
    messages: Vec<Value>,
    prepared: Option<DisplayPrepared>,
    index: Option<usize>,
    role: Option<String>,
    first_message: bool,
}

// The transient message is after every stored row, even if the projection read only a few of them.
fn append_transient(messages: &mut Vec<Value>, prepared: &mut Option<DisplayPrepared>, message: Value) -> usize {
    let index = if let Some(prepared) = prepared {
        let index = prepared.total;
        prepared.indices.push(index);
        prepared.total += 1;
        index
    } else { messages.len() };
    messages.push(message);
    index
}

fn history(messages: &[Value], prepared: Option<&DisplayPrepared>, budget: &Budget)
    -> Result<risunest_cbs_experimental::cbs::processor::HistoryAccess, StageError> {
    let Some(prepared) = prepared else { return complete_history(messages, budget) };
    prepared.history(messages, budget)
}

impl<R: Rng + Send> TextProcessor for DisplayText<R> {
    fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        let history = history(&self.messages, self.prepared.as_ref(), budget)?;
        let row = DisplayRow { index: self.index, role: self.role.as_deref(), first_message: self.first_message };
        self.cbs.run(input, &row, history, budget)
    }

    // A capture context runs no Lua listener and no host write, so nothing is fed back.
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> {
        Err(StageError::Invalid(Cow::Borrowed("display-write")))
    }
}

fn role_text(row: Option<&Value>, budget: &Budget) -> Result<Option<String>, StageError> {
    Ok(match row.map(|row| row.get(b"role", budget)).transpose()?.flatten() {
        Some(Value::Text(role)) => Some(String::from_utf16_lossy(&role.units().collect::<Vec<_>>())),
        _ => None,
    })
}

// The element a text key reads from an array: only a canonical array index (`"1"`, not `"01"` or `"1.0"`).
fn array_index(key: &Text) -> Option<usize> {
    let length = key.len_units();
    if length == 0 || length > 10 { return None; }
    let mut units = key.units();
    let first = units.next()?;
    if first == u16::from(b'0') { return (length == 1).then_some(0); }
    let mut value = 0u64;
    for unit in std::iter::once(first).chain(units) {
        if !(u16::from(b'0')..=u16::from(b'9')).contains(&unit) { return None; }
        value = value * 10 + u64::from(unit - u16::from(b'0'));
    }
    (value < u64::from(u32::MAX)).then_some(value as usize)
}

// `===` of two stored roles.
fn same_role(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left.unwrap_or(&Value::Undefined), right.unwrap_or(&Value::Undefined)) {
        (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => left == right,
        (Value::Text(left), Value::Text(right)) => left.equals(right),
        _ => false,
    }
}

fn config(input: &PromptInput, modules: &SelectedModules, scripts: &DisplayScriptHost, budget: &Budget)
    -> Result<ScriptRunnerConfig, StageError> {
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut config = ScriptRunnerConfig::new(script_records::stored_scripts(input, modules, scripts.regex_excluded, budget)?);
    config.display_recovery = scripts.display_recovery;
    config.emotions = script_records::emotion_images(&input.character, budget)?;
    let assets = input.character.get(b"additionalAssets", budget)?.and_then(Value::array).is_some_and(|assets| !assets.is_empty());
    config.dynamic_assets = settings.truthy("dynamicAssets", budget)? && assets;
    config.dynamic_assets_edit_display = settings.truthy("dynamicAssetsEditDisplay", budget)?;
    Ok(config)
}

fn greeting(input: &PromptInput, budget: &Budget) -> Result<Value, StageError> {
    let character = &input.character;
    let index = match input.conversation.get(b"fmIndex", budget)? {
        None | Some(Value::Undefined | Value::Null) => character.get(b"firstMsgIndex", budget)?,
        index => index,
    };
    let greeting = match index {
        None | Some(Value::Undefined | Value::Null) => None,
        Some(Value::Number(index)) if *index == -1.0 => None,
        Some(Value::Number(index)) if index.fract() == 0.0 && *index >= 0.0 => Some(*index as usize),
        Some(Value::Text(key)) => Some(array_index(key).unwrap_or(usize::MAX)),
        Some(_) => Some(usize::MAX),
    };
    let greeting = match greeting {
        None => match character.get(b"firstMessage", budget)? {
            None | Some(Value::Undefined | Value::Null) => Value::Text(Text::from_str("", budget)?),
            Some(value) => copy(value, budget)?,
        },
        Some(index) => match character.get(b"alternateGreetings", budget)?.and_then(Value::array).and_then(|list| list.get(index)) {
            Some(value) => copy(value, budget)?,
            None => Value::Undefined,
        },
    };
    Ok(greeting)
}

// Walk to the previous row with the same role. Only a missing match falls back to the greeting.
fn repeat_back(messages: &[Value], chat_index: i64, greeting: impl FnOnce() -> Result<Value, StageError>, budget: &Budget)
    -> Result<Value, StageError> {
    let Some(current) = usize::try_from(chat_index).ok().and_then(|index| messages.get(index)) else { return Ok(Value::Undefined) };
    let role = current.get(b"role", budget)?;
    for row in messages[..chat_index as usize].iter().rev() {
        budget.work(1)?;
        if same_role(row.get(b"role", budget)?, role) {
            return Ok(row.get(b"data", budget)?.map(|data| copy(data, budget)).transpose()?.unwrap_or(Value::Undefined));
        }
    }
    greeting()
}

/// The bounded or detached display pass, including the projection's own history.
pub(crate) struct DisplayScripts<R> {
    runner: Runner<DisplayText<R>>,
    live: Dependencies,
    stored: usize,
    /// The greeting selected by `fmIndex ?? firstMsgIndex ?? -1`.
    greeting: Value,
}

impl<R: Rng + Send> DisplayScripts<R> {
    pub(crate) fn new(records: &DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost, rng: R, budget: &Budget)
        -> Result<Self, StageError> {
        let input = &records.input;
        let modules = script_records::selected_modules(input, budget)?;
        let live = live_dependencies(input, &modules, scripts.plugin_edit_display, budget)?;
        let mut config = config(input, &modules, scripts, budget)?;
        config.capture_context = true;
        config.result_cache = false;
        let greeting = greeting(input, budget)?;
        let messages = records.messages.iter().map(|row| copy(row, budget)).collect::<Result<Vec<_>, _>>()?;
        let stored = messages.len();
        let prepared = records.prepared.clone();
        let text = DisplayText { cbs: DisplayCbs::new(records, host, rng, budget)?, messages, prepared,
            index: None, role: None, first_message: false };
        Ok(Self { runner: Runner::new(config, text, ResultLimits::NORMAL), live, stored, greeting })
    }

    /// What [`live_dependencies`] found for the conversation.
    pub(crate) fn live_dependencies(&self) -> &[&'static str] { &self.live.names }

    /// The display CBS context the pass parses with, which the style pass of the same row shares.
    pub(crate) fn cbs(&mut self) -> &mut DisplayCbs<R> { &mut self.runner.processor().cbs }

    /// The pass over `text`, the row's display text. For a transient reply without display recovery TypeScript runs the
    /// `display` triggers over the projection first, so `text` is what they left.
    pub(crate) fn run(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget) -> Result<DisplayScriptOutput, StageError> {
        let processor = self.runner.processor();
        // Keep the reply through its style pass, and drop it before rendering another row.
        if processor.messages.len() > self.stored {
            processor.messages.pop();
            if let Some(prepared) = &mut processor.prepared {
                prepared.indices.pop();
                prepared.total -= 1;
            }
        }
        let (chat_index, slot) = match row {
            DisplayScriptRow::Stored(index) => {
                let slot = processor.prepared.as_ref().map_or(Some(index), |p| p.indices.binary_search(&index).ok())
                    .filter(|slot| *slot < self.stored).ok_or_else(|| StageError::Invalid("display-row".into()))?;
                (index as i64, slot)
            }
            DisplayScriptRow::Greeting => (-1, 0),
            DisplayScriptRow::Transient(message) => {
                let index = append_transient(&mut processor.messages, &mut processor.prepared, copy(message, budget)?);
                (index as i64, self.stored)
            }
        };
        let (role, first_message) = match row {
            DisplayScriptRow::Greeting => (Some(String::from("char")), true),
            _ => (role_text(processor.messages.get(slot), budget)?, false),
        };
        processor.index = usize::try_from(chat_index).ok();
        processor.role = role;
        processor.first_message = first_message;
        self.pass(chat_index, text, budget)
    }

    fn pass(&mut self, chat_index: i64, text: &Text, budget: &Budget) -> Result<DisplayScriptOutput, StageError> {
        let processor = self.runner.processor();
        let chat_role = processor.role.as_deref().map(|role| Text::from_str(role, budget)).transpose()?;
        let conditions = CbsConditions { first_message: Some(processor.first_message), chat_role };
        let request = ScriptRequest { mode: ScriptMode::EditDisplay, input: text.copy(budget)?, chat_index, conditions };
        let mut step = self.runner.run(request, budget)?;
        let output = loop {
            match step {
                Step::Done(output) => break output,
                Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index })) => {
                    let reply = match repeat_back(&self.runner.processor().messages, chat_index, || Ok(copy(&self.greeting, budget)?), budget) {
                        Ok(source) => HostReply::Value(source),
                        Err(error) => {
                            let _ = self.runner.resume(HostReply::Cancelled, budget);
                            return Err(error);
                        }
                    };
                    step = self.runner.resume(reply, budget)?;
                }
                // A capture context makes no other host call.
                Step::NeedsHost(_) => {
                    let _ = self.runner.resume(HostReply::Cancelled, budget);
                    return Err(StageError::Invalid(Cow::Borrowed("display-host")));
                }
            }
        };
        // The display context keeps every write as text.
        if !output.effects.is_empty() { return Err(StageError::Invalid(Cow::Borrowed("display-effect"))); }
        finish(&self.runner, output, budget)
    }
}

/// The trigger and CBS share the live records. Host writes update both views before the next step.
struct LiveText<R> {
    input: PromptInput,
    modules: SelectedModules,
    previous_id: Option<Text>,
    cbs: DisplayCbs<R>,
}

impl<R: Rng + Send> TextProcessor for LiveText<R> {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        (&mut self.cbs).process(input, context, budget)
    }

    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        (&mut self.cbs).apply(effect, budget)?;
        match effect {
            Effect::CharacterField { field, value } =>
                self.input.character.define(field.copy(budget)?, Value::Text(value.copy(budget)?), budget)?,
            Effect::CharacterValue { field, value } =>
                self.input.character.define(field.copy(budget)?, copy(value, budget)?, budget)?,
            _ => apply_conversation_effect(&mut self.input.conversation, effect, budget)?,
        }
        Ok(())
    }
}

// Display triggers never request token counts, append messages or yield host calls.
struct DisplayTokens;
impl TokenCounter for DisplayTokens {
    fn count(&mut self, _: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid("display-host".into()))
    }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid("display-host".into()))
    }
}

impl<R: Rng + Send + Clone> LiveText<R> {
    fn messages(&self, budget: &Budget) -> Result<&[Value], StageError> {
        Ok(self.input.conversation.get(b"message", budget)?.unwrap_or(&Value::Undefined).stored_list())
    }

    fn trigger(&mut self, data: &Text, budget: &Budget) -> Result<Option<Text>, StageError> {
        let mut input = crate::native_generation::trigger_input(&self.input, &self.modules, budget)?;
        input.previous_trigger_id = self.previous_id.as_ref().map(|id| id.copy(budget)).transpose()?;
        Self::run_trigger(input, &mut self.cbs, data, budget)
    }

    fn run_trigger(input: TriggerInput, cbs: &mut DisplayCbs<R>, data: &Text, budget: &Budget) -> Result<Option<Text>, StageError> {
        let request = TriggerRequest {
            mode: TriggerMode::Display, display_mode: true, display: Some(data.copy(budget)?), manual_name: None,
            trigger_id: None, temp_vars: None, cbs_variables: TriggerCbsVariables::Conversation,
        };
        let rng = cbs.rng().clone();
        let mut run = TriggerRun::new(input, cbs, DisplayTokens, JsPatternEngine::default(), rng, RandomIds(OsEntropy));
        match run.run(request, budget) {
            Ok(Step::Done(output)) if output.effects.is_empty() => Ok(output.display),
            Ok(Step::Done(_)) => Err(StageError::Invalid("display-effect".into())),
            Ok(Step::NeedsHost(_)) => Err(StageError::Invalid("display-host".into())),
            // processScriptFull continues with the post-Lua text if runTrigger throws.
            Err(StageError::Invalid(_) | StageError::Limit(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// One active live display. The owner serializes rows and publishes each completed pass's regex writes once.
/// On error or cancellation discard this view, keeping any Lua writes already committed at the host boundary.
/// A clone of the RNG must draw from the same source, as both CBS and display triggers use Math.random.
pub(crate) struct LiveDisplayScripts<R> {
    runner: Runner<LiveText<R>>,
    published_lua: usize,
    live: Dependencies,
}

impl<R: Rng + Send + Clone> LiveDisplayScripts<R> {
    pub(crate) fn new(records: DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost,
        previous_id: Option<Text>, rng: R, budget: &Budget) -> Result<Self, StageError> {
        let DisplayRecords { mut input, messages, prepared } = records;
        if prepared.is_some() { return Err(StageError::Invalid("display-live-history".into())); }
        let modules = script_records::selected_modules(&input, budget)?;
        let live = live_dependencies(&input, &modules, scripts.plugin_edit_display, budget)?;
        let mut config = config(&input, &modules, scripts, budget)?;
        config.lua_listeners = live.names.contains(&"lua");
        config.plugin_hooks.edit_display = scripts.plugin_edit_display;
        attach_messages(&mut input, messages, budget)?;
        let cbs = DisplayCbs::live(&input, host, rng, previous_id.as_ref(), budget)?;
        let text = LiveText { input, modules, previous_id, cbs };
        // A trigger starting with triggerlua or triggercode can have display effects even under another event.
        let runner = Runner::new(config, text, ResultLimits::NORMAL).with_display_trigger(LiveText::trigger);
        Ok(Self { runner, published_lua: 0, live })
    }

    pub(crate) fn live_dependencies(&self) -> &[&'static str] { &self.live.names }

    pub(crate) fn cbs(&mut self) -> &mut DisplayCbs<R> { &mut self.runner.processor().cbs }

    pub(crate) fn start(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget)
        -> Result<Step<DisplayScriptOutput>, StageError> {
        let messages = self.runner.processor().messages(budget)?;
        let (chat_index, role) = match row {
            DisplayScriptRow::Greeting => (-1, Some(Text::from_str("char", budget)?)),
            DisplayScriptRow::Stored(index) if index < messages.len() => {
                let role = messages[index].get(b"role", budget)?.unwrap_or(&Value::Undefined).stored_text(budget)?;
                (index as i64, role)
            }
            _ => return Err(StageError::Invalid("display-row".into())),
        };
        let count = messages.len();
        if !self.runner.set_message_count(Some(count)) { return Err(StageError::Invalid("script-runner-busy".into())); }
        self.published_lua = 0;
        let conditions = CbsConditions { first_message: Some(chat_index < 0), chat_role: role };
        let request = ScriptRequest { mode: ScriptMode::EditDisplay, input: text.copy(budget)?, chat_index, conditions };
        let step = self.runner.run(request, budget)?;
        self.advance(step, budget)
    }

    /// The host publishes LuaReply.effects before resuming, as runLuaEditTriggerBatch does before plugins run.
    /// The runner applies them to this view and lists them first. Only the later regex writes leave the adapter.
    pub(crate) fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<DisplayScriptOutput>, StageError> {
        if let HostReply::Lua(lua) = &reply { self.published_lua = lua.effects.len(); }
        let step = self.runner.resume(reply, budget)?;
        self.advance(step, budget)
    }

    fn advance(&mut self, mut step: Step<ScriptOutput>, budget: &Budget) -> Result<Step<DisplayScriptOutput>, StageError> {
        loop {
            match step {
                Step::Done(mut output) => {
                    output.effects.drain(..std::mem::take(&mut self.published_lua));
                    return Ok(Step::Done(finish(&self.runner, output, budget)?));
                }
                Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index })) => {
                    let text = self.runner.processor();
                    let source = text.messages(budget).and_then(|rows| repeat_back(rows, chat_index, || greeting(&text.input, budget), budget));
                    match source {
                        Ok(value) => step = self.runner.resume(HostReply::Value(value), budget)?,
                        Err(error) => {
                            let _ = self.runner.resume(HostReply::Cancelled, budget);
                            return Err(error);
                        }
                    }
                }
                Step::NeedsHost(request) => return Ok(Step::NeedsHost(request)),
            }
        }
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct WireEdit {
    index: usize,
    data: WireText,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum WireScriptStep {
    Lua { text: WireText },
    Plugin { text: WireText },
    Done { text: WireText, edits: Vec<WireEdit>, emotions: Vec<(WireText, WireText)>, reads: Vec<WireText>, untracked: bool },
}

impl WireScriptStep {
    pub(crate) fn from_step(step: Step<DisplayScriptOutput>) -> Result<Self, StageError> {
        Ok(match step {
            Step::NeedsHost(HostRequest::Lua { payload: Value::Text(data), .. }) => Self::Lua { text: WireText::of(&data) },
            Step::NeedsHost(HostRequest::PluginHook { payload: Value::Text(data), .. }) => Self::Plugin { text: WireText::of(&data) },
            Step::NeedsHost(_) => return Err(StageError::Invalid("display-host".into())),
            Step::Done(output) => {
                let mut edits = Vec::new();
                for effect in output.effects {
                    let Effect::Message(risunest_ir::stage::MessageEdit::SetData { index, data: Value::Text(data) }) = effect else {
                        return Err(StageError::Invalid("display-effect".into()));
                    };
                    edits.push(WireEdit { index: index as usize, data: WireText::of(&data) });
                }
                let emotions = output.emotions.iter().map(|(name, image)| (WireText::of(name), WireText::of(image))).collect();
                Self::Done { text: WireText::of(&output.text), edits, emotions, reads: output.reads, untracked: output.untracked }
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum WireScriptReply {
    Lua { text: WireText, #[serde(default)] variables: Vec<(WireText, Option<WireText>)> },
    Plugin { text: WireText, #[serde(default)] variables: Vec<(WireText, Option<WireText>)> },
}

#[derive(Default)]
struct VariableReads {
    keys: BTreeSet<Vec<u16>>,
    units: usize,
    untracked: bool,
}

impl VariableReads {
    fn observe(cbs: &mut DisplayCbs<OsEntropy>) -> Arc<Mutex<Self>> {
        let reads = Arc::new(Mutex::new(Self::default()));
        let capture = reads.clone();
        cbs.observe_variables(move |key| capture.lock().unwrap().note(key));
        reads
    }

    fn take(reads: &Mutex<Self>) -> (Vec<WireText>, bool) {
        let reads = std::mem::take(&mut *reads.lock().unwrap());
        let keys = reads.keys.into_iter().map(|u| match String::from_utf16(&u) {
            Ok(key) => WireText::Text(key),
            Err(_) => WireText::Units { u },
        }).collect();
        (keys, reads.untracked)
    }

    fn note(&mut self, key: Option<&[u16]>) {
        let Some(key) = key else { self.untracked = true; return };
        if self.keys.contains(key) { return; }
        // Bound the per-row dependency list. A row with more dependencies refreshes on any variable change.
        self.units = self.units.saturating_add(key.len() + 1);
        if self.units > 65536 { self.untracked = true; return; }
        self.keys.insert(key.to_vec());
    }
}

/// Parse the delivered message before translation, with the unmodified reply in the projected history.
pub(crate) fn prepare_live_display(mut records: DisplayRecords, host: &DisplayHost, transient: Value, text: &Text, budget: &Budget)
    -> Result<(Text, Vec<WireText>, bool), StageError> {
    let mut cbs = DisplayCbs::new(&records, host, OsEntropy, budget)?;
    let reads = VariableReads::observe(&mut cbs);
    let role = role_text(Some(&transient), budget)?;
    let index = append_transient(&mut records.messages, &mut records.prepared, transient);
    let row = DisplayRow { index: Some(index), role: role.as_deref(), first_message: false };
    let history = history(&records.messages, records.prepared.as_ref(), budget)?;
    let text = cbs.message(text, &row, history, budget)?;
    let (keys, untracked) = VariableReads::take(&reads);
    Ok((text, keys, untracked))
}

fn attach_messages(input: &mut PromptInput, messages: Vec<Value>, budget: &Budget) -> Result<(), StageError> {
    let mut rows = OwnedVec::new(budget)?;
    for message in messages { rows.push(message)?; }
    input.conversation.define(Text::from_str("message", budget)?, Value::Array(rows), budget)?;
    Ok(())
}

struct DetachedTrigger {
    messages: Vec<Value>,
    host: DisplayHost,
}

enum PassKind {
    Capture { scripts: Box<DisplayScripts<OsEntropy>>, input: Box<PromptInput>, trigger: Option<Box<DetachedTrigger>> },
    Live(Box<LiveDisplayScripts<OsEntropy>>),
}

/// One row, retained until the sanitized style pass has observed the same history and host writes.
pub(crate) struct DisplayPass {
    kind: PassKind,
    reads: Arc<Mutex<VariableReads>>,
    pending_lua: Option<bool>,
}

impl DisplayPass {
    pub(crate) fn new(records: DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost, previous_id: Option<Text>,
        live: bool, budget: &Budget) -> Result<Self, StageError> {
        let reads;
        let kind = if live {
            let mut pass = LiveDisplayScripts::new(records, host, scripts, previous_id, OsEntropy, budget)?;
            reads = VariableReads::observe(pass.cbs());
            // A display trigger can also read variables directly, outside CBS.
            if !scripts.display_recovery && pass.live.display_trigger { reads.lock().unwrap().untracked = true; }
            PassKind::Live(Box::new(pass))
        } else {
            let mut pass = DisplayScripts::new(&records, host, scripts, OsEntropy, budget)?;
            reads = VariableReads::observe(pass.cbs());
            let trigger = if !scripts.display_recovery && pass.live.display_trigger {
                Some(Box::new(DetachedTrigger { messages: records.messages, host: host.clone() }))
            } else { None };
            PassKind::Capture { scripts: Box::new(pass), input: Box::new(records.input), trigger }
        };
        Ok(Self { kind, reads, pending_lua: None })
    }

    pub(crate) fn input(&mut self) -> &PromptInput {
        match &mut self.kind {
            PassKind::Capture { input, .. } => input,
            PassKind::Live(pass) => &pass.runner.processor().input,
        }
    }

    pub(crate) fn start(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget)
        -> Result<Step<DisplayScriptOutput>, StageError> {
        let step = match &mut self.kind {
            PassKind::Live(pass) => pass.start(row, text, budget)?,
            PassKind::Capture { scripts, input, trigger } => {
                let mut replacement = None;
                if matches!(row, DisplayScriptRow::Transient(_)) && (trigger.is_some() || scripts.live.names.contains(&"repeat-back")) {
                    let processor = scripts.runner.processor();
                    if processor.prepared.as_ref().is_some_and(|p| p.total != processor.messages.len()) {
                        return Err(StageError::Unsupported("history-unprepared".into()));
                    }
                }
                if let (DisplayScriptRow::Transient(message), Some(detached)) = (row, trigger.take()) {
                    let DetachedTrigger { mut messages, host } = *detached;
                    messages.push(copy(message, budget)?);
                    attach_messages(input, messages, budget)?;
                    let modules = script_records::selected_modules(input, budget)?;
                    let mut cbs = DisplayCbs::live(input, &host, OsEntropy, None, budget)?;
                    let mut trigger = crate::native_generation::trigger_input(input, &modules, budget)?;
                    // Both the trigger and its CBS already have a detached full history including the reply.
                    trigger.transient_display = true;
                    self.reads.lock().unwrap().untracked = true;
                    replacement = LiveText::run_trigger(trigger, &mut cbs, text, budget)?;
                }
                Step::Done(scripts.run(row, replacement.as_ref().unwrap_or(text), budget)?)
            }
        };
        Ok(self.report(step))
    }

    pub(crate) fn resume(&mut self, reply: WireScriptReply, budget: &Budget) -> Result<Step<DisplayScriptOutput>, StageError> {
        let PassKind::Live(pass) = &mut self.kind else { return Err(StageError::Invalid("display-reply".into())) };
        let (lua, text, variables) = match reply {
            WireScriptReply::Lua { text, variables } => (true, text, variables),
            WireScriptReply::Plugin { text, variables } => (false, text, variables),
        };
        if self.pending_lua.take() != Some(lua) { return Err(StageError::Invalid("display-reply".into())); }
        let value = Value::Text(text.text(budget)?);
        let mut effects = Vec::new();
        for (name, value) in variables {
            let value = match value { Some(text) => Value::Text(text.text(budget)?), None => Value::Undefined };
            let effect = Effect::ChatVariable { name: name.text(budget)?, value };
            if lua { effects.push(effect); } else { pass.runner.processor().apply(&effect, budget)?; }
        }
        let reply = if lua {
            HostReply::Lua(risunest_ir::stage::LuaReply { value, effects, stop_sending: false })
        } else { HostReply::Value(value) };
        let step = pass.resume(reply, budget)?;
        Ok(self.report(step))
    }

    fn report(&mut self, mut step: Step<DisplayScriptOutput>) -> Step<DisplayScriptOutput> {
        match &mut step {
            Step::NeedsHost(request) => self.pending_lua = Some(matches!(request, HostRequest::Lua { .. })),
            Step::Done(output) => (output.reads, output.untracked) = self.take_reads(),
        }
        step
    }

    pub(crate) fn take_reads(&mut self) -> (Vec<WireText>, bool) {
        VariableReads::take(&self.reads)
    }

    pub(crate) fn transient_text(&mut self, budget: &Budget) -> Result<Option<Text>, StageError> {
        let PassKind::Capture { scripts, .. } = &mut self.kind else { return Ok(None) };
        let processor = scripts.runner.processor();
        let Some(message) = processor.messages.get(scripts.stored) else { return Ok(None) };
        Ok(message.get(b"data", budget)?.unwrap_or(&Value::Undefined).stored_text(budget)?)
    }

    pub(crate) fn replace_history(&mut self, messages: Vec<Value>, prepared: DisplayPrepared) {
        if let PassKind::Capture { scripts, .. } = &mut self.kind {
            let processor = scripts.runner.processor();
            if processor.prepared.is_some() {
                let transient = if processor.messages.len() > scripts.stored { processor.messages.pop() } else { None };
                scripts.stored = messages.len();
                processor.messages = messages;
                processor.prepared = Some(prepared);
                if let Some(message) = transient {
                    append_transient(&mut processor.messages, &mut processor.prepared, message);
                }
            }
        }
    }

    pub(crate) fn styles(&mut self, payloads: &[Text], return_css_error: bool, budget: &Budget)
        -> Result<Vec<StyleOutcome>, StageError> {
        match &mut self.kind {
            PassKind::Live(pass) => {
                // Without a capture context decodeStyleContent calls risuChatParser with no row arguments.
                let row = DisplayRow { index: None, role: None, first_message: false };
                pass.cbs().styles(payloads, &row, return_css_error, || Ok(Default::default()), budget)
            }
            PassKind::Capture { scripts, .. } => {
                let processor = scripts.runner.processor();
                let row = DisplayRow { index: processor.index, role: processor.role.as_deref(), first_message: processor.first_message };
                processor.cbs.styles(payloads, &row, return_css_error,
                    || history(&processor.messages, processor.prepared.as_ref(), budget), budget)
            }
        }
    }
}

#[cfg(test)]
#[path = "render_display_regex_tests.rs"]
pub(crate) mod tests;
