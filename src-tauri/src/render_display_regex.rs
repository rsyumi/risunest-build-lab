//! The editdisplay pass over stored scripts. A bounded projection or detached reply uses DisplayScripts.
//! LiveDisplayScripts owns the selected conversation and yields the Lua listeners and plugin hooks to the caller.

use crate::asset_lists::{AssetLists, AssetOwner};
use crate::native_generation::Patterns;
use crate::native_script::lua_thread::display::{self, DisplayLua, Listen, ListenerRow, Listening, Progress, VariableObserver};
use crate::render_display::WireText;
use crate::render_display_cbs::history::History;
use crate::render_display_cbs::{complete_history, DisplayCbs, DisplayHost, DisplayPrepared, DisplayRecords, DisplayRow};
use crate::script_records::{self, ChatScripts};
use risunest_cbs_experimental::cbs::processor::HistoryRead;
use risunest_ir::clock::LocalDate;
use risunest_ir::rng::{OsEntropy, Rng};
use risunest_ir::stage::{CbsConditions, ConversationRead, Effect, HostReply, HostRequest, LuaReply, LuaView, PageCall, ScopedTextProcessor,
    ScriptMode, ScriptOutput, ScriptRequest, ScriptRunner, StageError, Step, TextContext, TextOutput, TextProcessor, TextScope, TextVariables,
    TokenCounter, TokenInput, TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::edits::apply_conversation_effect;
use risunest_records::modules::SelectedModules;
use risunest_records::root::{copy, is_text, Root};
use risunest_records::{preset::Preset, settings::Settings};
use risunest_regex::cache::ResultLimits;
use risunest_regex::directives;
use risunest_regex::runner::{OutputLimits, Runner, ScriptRunnerConfig, Untold};
use risunest_regex::timeout_memory::TimeoutMemory;
use risunest_render::StyleOutcome;
use risunest_triggers::{input::{RandomIds, TriggerInput}, runner::TriggerRun};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::{atomic::AtomicBool, Arc, LazyLock, Mutex, PoisonError};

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
    reads: WireReads,
    /// The page puts the closest asset names into `text` (`dynamicAssets`).
    dynamic_assets: bool,
    /// The chat variables the native listeners wrote, unless the plugin request already carried them.
    variables: Vec<WireVariable>,
    /// The steps that could not run here. `text` is what the others left.
    skipped: Vec<&'static str>,
    /// A listener ran out of time.
    timed_out: bool,
    /// A regex script went past a limit and was left out.
    untold: Untold,
}

impl DisplayScriptOutput {
    fn text(text: Text) -> Self {
        Self { text, effects: Vec::new(), emotions: Vec::new(), reads: WireReads::default(), dynamic_assets: false, variables: Vec::new(),
            skipped: Vec::new(), timed_out: false, untold: Untold::default() }
    }

    /// The `text` the scripts had made before `error` left the rest of them out.
    fn without_scripts(text: Text, error: &StageError) -> Self {
        let untold = Untold::default();
        if matches!(error, StageError::Limit(_)) { display_limits().tell(&untold); }
        Self { skipped: vec!["regex"], untold, ..Self::text(text) }
    }
}

/// The rules and trigger patterns a limit stopped in a display: no later row waits for them again. Their memory is the one
/// of the app.
static LIMITS: LazyLock<Mutex<Arc<OutputLimits>>> = LazyLock::new(Mutex::default);

pub(crate) fn display_limits() -> Arc<OutputLimits> { LIMITS.lock().unwrap_or_else(PoisonError::into_inner).clone() }

/// The text that a display trigger leaves.
pub(crate) fn shown_text(display: Option<Value>) -> Option<Text> {
    match display { Some(Value::Text(text)) => Some(text), _ => None }
}

fn timeout_memory() -> Arc<TimeoutMemory> { display_limits().memory() }

/// The limits of one send, preview, button press or other run. They leave out the searches that ran out of time in an earlier
/// one or in a display.
pub(crate) fn run_limits(notice: Option<Arc<dyn Fn() + Send + Sync>>) -> Arc<OutputLimits> {
    Arc::new(OutputLimits::new(notice).with_memory(timeout_memory()))
}

/// A page that loads again tries every rule again. A display or a send of the page before keeps the record that it began with.
pub(crate) fn reset_display_limits() { *LIMITS.lock().unwrap_or_else(PoisonError::into_inner) = Arc::default(); }

fn finish<P: TextProcessor>(runner: &Runner<P>, output: ScriptOutput, budget: &Budget) -> Result<DisplayScriptOutput, StageError> {
    let mut emotions = Vec::new();
    for event in &runner.report().emotions {
        if let Some(image) = &event.image { emotions.push((event.name.copy(budget)?, image.copy(budget)?)); }
    }
    let mut skipped = if runner.report().declined { vec!["regex"] } else { Vec::new() };
    if runner.report().cbs_limited { skipped.push("cbs"); }
    let untold = runner.report().untold.clone();
    Ok(DisplayScriptOutput { effects: output.effects, emotions, skipped, untold, ..DisplayScriptOutput::text(output.text) })
}

fn starts_with(value: &[u16], prefix: &str) -> bool {
    let prefix: Vec<u16> = prefix.encode_utf16().collect();
    value.starts_with(&prefix)
}

struct Dependencies {
    names: Vec<&'static str>,
    display_trigger: bool,
}

struct StoredTrigger<'a> {
    effects: &'a [Value],
    conditions: &'a [Value],
    /// The first effect is `triggerlua`.
    listener: bool,
    /// The first effect is `triggerlua` or `triggercode`, which `canRunTrigger` runs in every mode.
    any_mode: bool,
    /// The type is `display`.
    display: bool,
}

/// The triggers of the character, then those of each selected module.
fn stored_triggers<'a>(input: &'a PromptInput, modules: &'a SelectedModules, budget: &Budget) -> Result<Vec<StoredTrigger<'a>>, StageError> { let _span = risunest_ir::span!("display.stored_triggers");
    let mut lists = vec![input.character.get(b"triggerscript", budget)?];
    for module in modules.records() { lists.push(module.get(b"trigger", budget)?); }
    lists.into_iter().flatten().flat_map(Value::stored_list).map(|trigger| {
        budget.work(1)?;
        let list = |key: &[u8]| Ok::<_, StageError>(trigger.get(key, budget)?.and_then(Value::array).unwrap_or_default());
        let effects = list(b"effect")?;
        let first = effects.first().map(|effect| effect.get(b"type", budget)).transpose()?.flatten();
        let listener = is_text(first, "triggerlua");
        Ok(StoredTrigger { effects, conditions: list(b"conditions")?, listener, any_mode: listener || is_text(first, "triggercode"),
            display: is_text(trigger.get(b"type", budget)?, "display") })
    }).collect()
}

/// The code of each Lua listener, as the script engine reads a stored value for its text.
fn listener_codes(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<Vec<String>, StageError> {
    stored_triggers(input, modules, budget)?.iter().filter(|trigger| trigger.listener).map(|trigger| {
        Ok(match trigger.effects[0].get(b"code", budget)? {
            None | Some(Value::Undefined) => "undefined".into(),
            Some(Value::Null) => "null".into(),
            Some(code) => code.stored_text(budget)?.map(|code| lossy(&code)).unwrap_or_default(),
        })
    }).collect()
}

/// The first message the display triggers read: their `exists` conditions join the last `depth` messages. Their effects
/// read none, and their CBS loads what it reads.
fn trigger_start(input: &PromptInput, modules: &SelectedModules, total: usize, budget: &Budget) -> Result<usize, StageError> {
    let mut start = total;
    for trigger in stored_triggers(input, modules, budget)?.iter().filter(|trigger| trigger.display || trigger.any_mode) {
        for condition in trigger.conditions.iter().filter(|condition| condition.object().is_some()) {
            if !is_text(condition.get(b"type", budget)?, "exists") { continue; }
            // A depth that names no last messages slices from the first one.
            let depth = condition.get(b"depth", budget)?.map(|depth| depth.stored_number(budget)).transpose()?.flatten();
            start = depth.filter(|depth| *depth >= 1.0).map_or(0, |depth| start.min(total.saturating_sub(depth as usize)));
        }
    }
    Ok(start)
}

fn lossy(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

/// `collectLiveChatParserUnsafeDependencies` (`src/ts/selectedConversationLiveParserProjection.ts`) over what the chat
/// screen feeds it, with its names and order: `lua` for a trigger of the character or a selected module whose first
/// effect is `triggerlua`, `display-trigger` for one of type `display`, `plugin-v2` for the request's `editdisplay`
/// plugin hook count, then `inject` and `repeat-back` for an `editdisplay` plan entry of the preset, character and
/// module scripts that injects or repeats back, read without the startup exclusion as TypeScript reads them.
fn live_dependencies(input: &PromptInput, modules: &SelectedModules, scripts: &ChatScripts, plugin_edit_display: usize, budget: &Budget)
    -> Result<Dependencies, StageError> {
    let (mut lua, mut display, mut display_trigger) = (false, false, false);
    for trigger in stored_triggers(input, modules, budget)? {
        lua |= trigger.listener;
        display |= trigger.display;
        // The display interpreter skips the listener itself, whose variable reads are tracked apart.
        if trigger.display || trigger.any_mode {
            display_trigger |= !trigger.conditions.is_empty() || trigger.effects.len() > usize::from(trigger.any_mode);
        }
    }
    let mut dependencies = Vec::new();
    if lua { dependencies.push("lua"); }
    if display { dependencies.push("display-trigger"); }
    if plugin_edit_display > 0 { dependencies.push("plugin-v2"); }
    if scripts.entries().any(|entry| entry.has_action("inject") || starts_with(&entry.replacement, "@@inject")) {
        dependencies.push("inject");
    }
    if scripts.entries().any(|entry| directives::repeats_back(entry, 0)) { dependencies.push("repeat-back"); }
    Ok(Dependencies { names: dependencies, display_trigger })
}

/// The CBS of one row's pass: the display CBS context over the conversation as the row's projection holds it.
struct DisplayText<R> {
    cbs: DisplayCbs<R>,
    /// The stored messages, then the transient reply during its pass.
    messages: Vec<Value>,
    prepared: Option<DisplayPrepared>,
    /// The CBS loads the messages it reads, so `messages` is empty.
    lazy: bool,
    index: Option<usize>,
    role: Option<String>,
    first_message: bool,
}

impl<R> DisplayText<R> {
    // None when the CBS reads its own history.
    fn access(&self, budget: &Budget) -> Result<Option<risunest_cbs_experimental::cbs::processor::HistoryAccess>, StageError> {
        if self.lazy { return Ok(None); }
        history(&self.messages, self.prepared.as_ref(), budget).map(Some)
    }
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
    fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> { let _span = risunest_ir::hot!("display.cbs-process");
        let history = self.access(budget)?;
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
        Some(Value::Text(role)) => Some(lossy(role)),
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

fn config(input: &PromptInput, lists: Option<&AssetLists>, stored: &ChatScripts, scripts: &DisplayScriptHost, budget: &Budget)
    -> Result<ScriptRunnerConfig, StageError> { let _span = risunest_ir::span!("display.regex-config");
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut config = ScriptRunnerConfig::of_prepared(stored.running(scripts.regex_excluded));
    config.display_recovery = scripts.display_recovery;
    config.emotions = script_records::named_emotions(&input.character, &config.prepared, lists, budget)?;
    let assets = input.character.get(b"additionalAssets", budget)?;
    let assets = assets.and_then(Value::array).is_some_and(|assets| !assets.is_empty()) || AssetOwner::of(assets, budget)?.is_some();
    config.dynamic_assets = settings.truthy("dynamicAssets", budget)? && assets;
    config.dynamic_assets_edit_display = settings.truthy("dynamicAssetsEditDisplay", budget)?;
    Ok(config)
}

// For a pass that loads what it reads: no other engine displays its row, so what this one declines is left out. The asset
// names stay with the page; true when it has to look them up after the scripts, also when there are none.
fn without_other_engine(config: &mut ScriptRunnerConfig) -> bool {
    config.skip_declined = true;
    std::mem::take(&mut config.dynamic_assets) && config.dynamic_assets_edit_display && !config.display_recovery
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
    /// The stored messages, when the pass loads what it reads.
    history: Option<History>,
    dynamic_assets: bool,
    stored: usize,
    /// The greeting selected by `fmIndex ?? firstMsgIndex ?? -1`.
    greeting: Value,
}

impl<R: Rng + Send> DisplayScripts<R> {
    pub(crate) fn new(records: &DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost, rng: R, budget: &Budget)
        -> Result<Self, StageError> { let _span = risunest_ir::span!("display.regex-new");
        let input = &records.input;
        let modules = script_records::selected_modules(input, budget)?;
        let lists = records.history.as_ref().map(History::lists);
        let stored = ChatScripts::read(input, &modules, lists.as_ref(), ScriptMode::EditDisplay, budget)?;
        let live = live_dependencies(input, &modules, &stored, scripts.plugin_edit_display, budget)?;
        let mut config = config(input, lists.as_ref(), &stored, scripts, budget)?;
        config.capture_context = true;
        config.result_cache = false;
        let greeting = greeting(input, budget)?;
        let messages = records.messages.iter().map(|row| copy(row, budget)).collect::<Result<Vec<_>, _>>()?;
        let stored = messages.len();
        let prepared = records.prepared.clone();
        let history = records.history.clone();
        let dynamic_assets = history.is_some() && without_other_engine(&mut config);
        let mut cbs = DisplayCbs::new(records, host, rng, budget)?;
        if let Some(history) = &history { cbs.set_history(history.clone(), None); }
        let text = DisplayText { cbs, messages, prepared, lazy: history.is_some(), index: None, role: None, first_message: false };
        let mut runner = Runner::new(config, text, ResultLimits::NORMAL);
        runner.set_output_limits(display_limits());
        Ok(Self { runner, live, history, dynamic_assets, stored, greeting })
    }

    /// What [`live_dependencies`] found for the conversation.
    #[cfg(test)]
    pub(crate) fn live_dependencies(&self) -> &[&'static str] { &self.live.names }

    /// The display CBS context the pass parses with, which the style pass of the same row shares.
    pub(crate) fn cbs(&mut self) -> &mut DisplayCbs<R> { &mut self.runner.processor().cbs }

    fn row_index(&self, row: DisplayScriptRow<'_>) -> Option<i64> {
        match row {
            DisplayScriptRow::Stored(index) => i64::try_from(index).ok(),
            DisplayScriptRow::Greeting => None,
            DisplayScriptRow::Transient(_) => self.history.as_ref().and_then(|history| i64::try_from(history.len()).ok()),
        }
    }

    /// The pass over `text`, the row's display text. For a transient reply without display recovery TypeScript runs the
    /// `display` triggers over the projection first, so `text` is what they left.
    pub(crate) fn run(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget) -> Result<DisplayScriptOutput, StageError> { let _span = risunest_ir::span!("display.regex-run");
        let processor = self.runner.processor();
        if let Some(stored) = &self.history {
            let mut history = stored.clone();
            let (index, role) = place(&mut history, row, budget)?;
            processor.index = index;
            processor.role = role;
            processor.first_message = index.is_none();
            processor.cbs.set_history(history, index);
            return self.pass(index.map_or(-1, |index| index as i64), text, budget);
        }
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

    fn pass(&mut self, chat_index: i64, text: &Text, budget: &Budget) -> Result<DisplayScriptOutput, StageError> { let _span = risunest_ir::span!("display.regex-pass");
        let processor = self.runner.processor();
        let chat_role = processor.role.as_deref().map(|role| Text::from_str(role, budget)).transpose()?;
        let conditions = CbsConditions { first_message: Some(processor.first_message), chat_role };
        let request = ScriptRequest { mode: ScriptMode::EditDisplay, input: text.copy(budget)?, chat_index, conditions };
        let mut step = self.runner.run(request, budget)?;
        let output = loop {
            match step {
                Step::Done(output) => break output,
                Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index })) => {
                    let processor = self.runner.processor();
                    let greeting = || copy(&self.greeting, budget);
                    let source = match processor.cbs.history() {
                        Some(history) => history.repeat_back(chat_index, greeting, budget),
                        None => repeat_back(&processor.messages, chat_index, greeting, budget),
                    };
                    let reply = match source {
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

// The index and role of `row` in the history its projection has, which gains a transient reply.
fn place(history: &mut History, row: DisplayScriptRow<'_>, budget: &Budget) -> Result<(Option<usize>, Option<String>), StageError> {
    let index = match row {
        DisplayScriptRow::Stored(index) if index < history.len() => index,
        DisplayScriptRow::Stored(_) => return Err(StageError::Invalid("display-row".into())),
        DisplayScriptRow::Greeting => return Ok((None, Some("char".into()))),
        DisplayScriptRow::Transient(message) => history.push(message, budget)?,
    };
    Ok((Some(index), history.role(index)?.and_then(|role| role.as_str().map(str::to_owned))))
}

/// The trigger and CBS share the live records. Host writes update both views before the next step.
struct LiveText<R> {
    input: PromptInput,
    modules: SelectedModules,
    previous_id: Option<Text>,
    cbs: DisplayCbs<R>,
    /// The text of the last step that ran, for a pass that loads the messages it reads.
    latest: Option<Text>,
    skipped: Vec<&'static str>,
    /// The stops of the display trigger.
    untold: Untold,
    reads: Arc<Mutex<DisplayReads>>,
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
            // The history the CBS reads holds the messages.
            Effect::Message(_) if self.cbs.history().is_some() => {}
            _ => apply_conversation_effect(&mut self.input.conversation, effect, budget)?,
        }
        Ok(())
    }
}

// The messages the triggers read, as the loaded end of the conversation.
fn load_trigger(trigger: &mut TriggerInput, input: &PromptInput, modules: &SelectedModules, history: &History, reads: &Mutex<DisplayReads>,
    budget: &Budget) -> Result<(), StageError> {
    let start = trigger_start(input, modules, history.len(), budget)?;
    if start < history.len() {
        let mut reads = reads.lock().unwrap();
        reads.history.note(HistoryRead::Count);
        reads.history.note(HistoryRead::Rows(start..history.len()));
    }
    trigger.messages = history.values(start..history.len(), budget)?;
    trigger.history_start = start;
    Ok(())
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

    // Whether the display goes on without the step that failed: no other engine displays a row that loads what it reads.
    fn leaves_out(&self, error: &StageError) -> bool { self.latest.is_some() && !matches!(error, StageError::Cancelled) }

    fn trigger(&mut self, data: &Text, budget: &Budget) -> Result<Option<Text>, StageError> {
        match self.display_trigger(data, budget) {
            Ok(text) => {
                if let (Some(latest), Some(text)) = (&mut self.latest, &text) { *latest = text.copy(budget)?; }
                Ok(text)
            }
            Err(error) if self.leaves_out(&error) => {
                self.skipped.push("display-trigger");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn display_trigger(&mut self, data: &Text, budget: &Budget) -> Result<Option<Text>, StageError> {
        let mut input = crate::native_generation::trigger_input(&self.input, &self.modules, budget)?;
        if let Some(history) = self.cbs.history() { load_trigger(&mut input, &self.input, &self.modules, history, &self.reads, budget)?; }
        input.previous_trigger_id = self.previous_id.as_ref().map(|id| id.copy(budget)).transpose()?;
        Self::run_trigger(input, &mut self.cbs, data, &self.untold, budget)
    }

    fn run_trigger(input: TriggerInput, cbs: &mut DisplayCbs<R>, data: &Text, untold: &Untold, budget: &Budget)
        -> Result<Option<Text>, StageError> {
        let request = TriggerRequest {
            mode: TriggerMode::Display, display_mode: true, display: Some(Value::Text(data.copy(budget)?)), manual_name: None,
            trigger_id: None, temp_vars: None, cbs_variables: TriggerCbsVariables::Conversation,
        };
        let rng = cbs.rng().clone();
        let patterns = Patterns::new(Some(display_limits())).with_untold(untold);
        let step = TriggerRun::new(input, cbs, DisplayTokens, patterns, rng, RandomIds(OsEntropy)).run(request, budget);
        match step {
            Ok(Step::Done(output)) if output.effects.is_empty() => Ok(shown_text(output.display)),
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
    dynamic_assets: bool,
}

impl<R: Rng + Send + Clone> LiveDisplayScripts<R> {
    pub(crate) fn new(records: DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost,
        previous_id: Option<Text>, rng: R, budget: &Budget) -> Result<Self, StageError> {
        let DisplayRecords { mut input, messages, prepared, history } = records;
        if prepared.is_some() { return Err(StageError::Invalid("display-live-history".into())); }
        let modules = script_records::selected_modules(&input, budget)?;
        let lists = history.as_ref().map(History::lists);
        let stored = ChatScripts::read(&input, &modules, lists.as_ref(), ScriptMode::EditDisplay, budget)?;
        let live = live_dependencies(&input, &modules, &stored, scripts.plugin_edit_display, budget)?;
        let mut config = config(&input, lists.as_ref(), &stored, scripts, budget)?;
        config.lua_listeners = live.names.contains(&"lua");
        config.plugin_hooks.edit_display = scripts.plugin_edit_display;
        let dynamic_assets = history.is_some() && without_other_engine(&mut config);
        if history.is_none() { attach_messages(&mut input, messages, budget)?; }
        let mut cbs = DisplayCbs::live(&input, lists.as_ref(), host, rng, previous_id.as_ref(), budget)?;
        let reads = Arc::default();
        DisplayReads::observe(&reads, &mut cbs);
        if let Some(history) = history { cbs.set_history(history, None); }
        let text = LiveText { input, modules, previous_id, cbs, latest: None, skipped: Vec::new(), untold: Untold::default(), reads };
        // A trigger starting with triggerlua or triggercode can have display effects even under another event.
        let mut runner = Runner::new(config, text, ResultLimits::NORMAL).with_display_trigger(LiveText::trigger);
        runner.set_output_limits(display_limits());
        Ok(Self { runner, published_lua: 0, live, dynamic_assets })
    }

    pub(crate) fn live_dependencies(&self) -> &[&'static str] { &self.live.names }

    pub(crate) fn cbs(&mut self) -> &mut DisplayCbs<R> { &mut self.runner.processor().cbs }

    pub(crate) fn start(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget)
        -> Result<Step<DisplayScriptOutput>, StageError> {
        let live = self.runner.processor();
        let mut history = live.cbs.history().cloned();
        // A reply that no record holds yet is the last message while its pass runs.
        if let (DisplayScriptRow::Transient(message), Some(history)) = (row, &mut history) { history.push(message, budget)?; }
        let count = match &history { Some(history) => history.len(), None => live.messages(budget)?.len() };
        let index = match row {
            DisplayScriptRow::Greeting => None,
            DisplayScriptRow::Stored(index) if index < count => Some(index),
            DisplayScriptRow::Transient(_) if history.is_some() => count.checked_sub(1),
            _ => return Err(StageError::Invalid("display-row".into())),
        };
        let role = |row: &Value| row.get(b"role", budget)?.unwrap_or(&Value::Undefined).stored_text(budget);
        let role = match (index, &history) {
            (None, _) => Some(Text::from_str("char", budget)?),
            (Some(index), Some(history)) => role(&history.value(index, budget)?)?,
            (Some(index), None) => role(&live.messages(budget)?[index])?,
        };
        let chat_index = index.map_or(-1, |index| index as i64);
        if let Some(history) = history {
            live.cbs.set_history(history, index);
            live.latest = Some(text.copy(budget)?);
        }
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
                    let greeting = || greeting(&text.input, budget);
                    let source = match text.cbs.history() {
                        Some(history) => {
                            DisplayReads::repeat_back(&text.reads, chat_index);
                            history.repeat_back(chat_index, greeting, budget)
                        }
                        None => text.messages(budget).and_then(|rows| repeat_back(rows, chat_index, greeting, budget)),
                    };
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

/// A chat variable the listeners wrote, with its last value; undefined has none.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct WireVariable {
    name: WireText,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Json>,
}

/// A variable's value as a store keeps it: JSON has no undefined, no NaN and no isolated surrogate.
fn wire_value(value: &Value) -> Option<Json> {
    Some(match value {
        Value::Undefined => return None,
        Value::Null => Json::Null,
        Value::Bool(value) => Json::Bool(*value),
        Value::Number(value) => serde_json::Number::from_f64(*value).map_or(Json::Null, Json::Number),
        Value::Text(text) => Json::String(lossy(text)),
        Value::Array(items) => Json::Array(items.as_slice().iter().map(|item| wire_value(item).unwrap_or(Json::Null)).collect()),
        Value::Object(fields) => Json::Object(fields.as_slice().iter().filter_map(|(key, value)| Some((lossy(key), wire_value(value)?))).collect()),
    })
}

/// The variables the listeners left other than `conversation` holds them, each once.
fn written(conversation: &Value, effects: &[Effect], budget: &Budget) -> Result<Vec<WireVariable>, StageError> {
    let mut last: Vec<(&Text, &Value)> = Vec::new();
    for effect in effects {
        let Effect::ChatVariable { name, value } = effect else { return Err(StageError::Invalid("display-effect".into())) };
        budget.work(last.len().saturating_add(1))?;
        match last.iter_mut().find(|(known, _)| *known == name) {
            Some(entry) => entry.1 = value,
            None => last.push((name, value)),
        }
    }
    let state = conversation.get(b"scriptstate", budget)?.unwrap_or(&Value::Undefined).stored_fields();
    let mut variables = Vec::new();
    for (name, value) in last {
        budget.work(state.len().saturating_add(1))?;
        let stored = state.iter().find(|(key, _)| key.len_units() == name.len_units() + 1 && key.units().skip(1).eq(name.units())
            && key.units().next() == Some(u16::from(b'$')));
        let value = wire_value(value);
        if value != stored.and_then(|(_, stored)| wire_value(stored)) { variables.push(WireVariable { name: WireText::of(name), value }); }
    }
    Ok(variables)
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum WireScriptStep {
    Lua { text: WireText },
    Plugin { text: WireText, #[serde(skip_serializing_if = "Vec::is_empty")] variables: Vec<WireVariable> },
    /// A native listener asks for the character's or persona's avatar as inlay text.
    Avatar { avatar: &'static str },
    Done {
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<WireText>,
        edits: Vec<WireEdit>, emotions: Vec<(WireText, WireText)>,
        #[serde(flatten)]
        reads: WireReads,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        dynamic_assets: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        variables: Vec<WireVariable>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<&'static str>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        timed_out: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        regex_timed_out: bool,
    },
}

impl WireScriptStep {
    /// `variables` are those the plugin request hands over.
    pub(crate) fn from_step(step: Step<DisplayScriptOutput>, variables: Vec<WireVariable>) -> Result<Self, StageError> {
        Ok(match step {
            Step::NeedsHost(HostRequest::Lua { payload: Value::Text(data), .. }) => Self::Lua { text: WireText::of(&data) },
            Step::NeedsHost(HostRequest::PluginHook { payload: Value::Text(data), .. }) => Self::Plugin { text: WireText::of(&data), variables },
            Step::NeedsHost(HostRequest::Page(PageCall::GetMainImage { persona })) => Self::Avatar { avatar: if persona { "persona" } else { "character" } },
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
                Self::Done { text: Some(WireText::of(&output.text)), edits, emotions, reads: output.reads, dynamic_assets: output.dynamic_assets,
                    variables: output.variables, skipped: output.skipped, timed_out: output.timed_out, regex_timed_out: output.untold.tell() }
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum WireScriptReply {
    Lua { text: WireText, #[serde(default)] variables: Vec<(WireText, Option<WireText>)> },
    Plugin { text: WireText, #[serde(default)] variables: Vec<(WireText, Option<WireText>)> },
    /// The inlay text, empty without an avatar, or the message its lookup failed with.
    Avatar { text: Option<WireText>, error: Option<WireText> },
}

/// Separate ranges of messages a row can name before every change of the conversation refreshes it.
const READ_RANGES: usize = 64;

/// The messages a display read, so that the page displays the row again when one of them changes.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct HistoryReads {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    all: bool,
    /// The number of messages.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    count: bool,
    /// From each start up to its end, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    rows: Vec<(usize, usize)>,
}

impl HistoryReads {
    fn is_empty(&self) -> bool { !self.all && !self.count && self.rows.is_empty() }

    fn note(&mut self, read: HistoryRead) {
        match read {
            _ if self.all => {}
            HistoryRead::All => *self = Self { all: true, ..Self::default() },
            HistoryRead::Count => self.count = true,
            HistoryRead::Rows(rows) if rows.is_empty() => {}
            HistoryRead::Rows(rows) => {
                let first = self.rows.partition_point(|(_, end)| *end < rows.start);
                let last = first + self.rows[first..].partition_point(|(start, _)| *start <= rows.end);
                let start = self.rows[first..last].first().map_or(rows.start, |(start, _)| rows.start.min(*start));
                let end = self.rows[first..last].last().map_or(rows.end, |(_, end)| rows.end.max(*end));
                self.rows.splice(first..last, [(start, end)]);
                if self.rows.len() > READ_RANGES { self.note(HistoryRead::All); }
            }
        }
    }
}

/// What a display read of the conversation.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct WireReads {
    reads: Vec<WireText>,
    untracked: bool,
    #[serde(skip_serializing_if = "HistoryReads::is_empty")]
    history: HistoryReads,
}

#[derive(Debug, Default)]
struct DisplayReads {
    keys: BTreeSet<Vec<u16>>,
    units: usize,
    untracked: bool,
    history: HistoryReads,
}

impl DisplayReads {
    fn observe<R: Rng + Send>(reads: &Arc<Mutex<Self>>, cbs: &mut DisplayCbs<R>) {
        let capture = reads.clone();
        cbs.observe_variables(move |key| capture.lock().unwrap().note(key));
        let capture = reads.clone();
        cbs.observe_history(move |read| capture.lock().unwrap().history.note(read));
    }

    // The walk back ends at a message of the same role, at the latest at the first one.
    fn repeat_back(reads: &Mutex<Self>, chat_index: i64) {
        if let Ok(index) = usize::try_from(chat_index) { reads.lock().unwrap().history.note(HistoryRead::Rows(0..index.saturating_add(1))); }
    }

    fn observer(reads: &Arc<Mutex<Self>>) -> VariableObserver {
        let reads = reads.clone();
        Arc::new(move |key| reads.lock().unwrap().note(key))
    }

    fn take(reads: &Mutex<Self>) -> WireReads {
        let reads = std::mem::take(&mut *reads.lock().unwrap());
        let keys = reads.keys.into_iter().map(|u| match String::from_utf16(&u) {
            Ok(key) => WireText::Text(key),
            Err(_) => WireText::Units { u },
        }).collect();
        WireReads { reads: keys, untracked: reads.untracked, history: reads.history }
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

/// Parses a row's text before translation, with the unmodified row in the projected history. `markup` is the custom HTML
/// around the row, which keeps its variables.
pub(crate) fn prepare_display(mut records: DisplayRecords, host: &DisplayHost, row: DisplayScriptRow<'_>, text: &Text, markup: bool, budget: &Budget)
    -> Result<(Text, WireReads), StageError> {
    let mut cbs = DisplayCbs::new(&records, host, OsEntropy, budget)?;
    let reads = Arc::default();
    DisplayReads::observe(&reads, &mut cbs);
    let (index, role, history) = if let Some(mut rows) = records.history.take() {
        let (index, role) = place(&mut rows, row, budget)?;
        cbs.set_history(rows, index);
        (index, role, None)
    } else {
        let DisplayScriptRow::Transient(message) = row else { return Err(StageError::Unsupported("display-history".into())) };
        let index = append_transient(&mut records.messages, &mut records.prepared, copy(message, budget)?);
        (Some(index), role_text(Some(message), budget)?, Some(history(&records.messages, records.prepared.as_ref(), budget)?))
    };
    let row = DisplayRow { index, role: role.as_deref(), first_message: index.is_none() };
    let text = if markup {
        let output = cbs.run(text, &row, history, budget)?;
        if !output.effects.is_empty() { return Err(StageError::Invalid("display-effect".into())); }
        output.text
    } else { cbs.message(text, &row, history, budget)? };
    Ok((text, DisplayReads::take(&reads)))
}

fn attach_messages(input: &mut PromptInput, messages: Vec<Value>, budget: &Budget) -> Result<(), StageError> {
    let mut rows = OwnedVec::new(budget)?;
    for message in messages { rows.push(message)?; }
    input.conversation.define(Text::from_str("message", budget)?, Value::Array(rows), budget)?;
    Ok(())
}

struct DetachedTrigger {
    messages: Vec<Value>,
    history: Option<History>,
    host: DisplayHost,
}

impl DetachedTrigger {
    fn run(self, input: &mut PromptInput, message: &Value, text: &Text, reads: &Arc<Mutex<DisplayReads>>, untold: &Untold,
        budget: &Budget) -> Result<Option<Text>, StageError> {
        let Self { mut messages, mut history, host } = self;
        match &mut history {
            Some(history) => { history.push(message, budget)?; }
            None => {
                messages.push(copy(message, budget)?);
                attach_messages(input, messages, budget)?;
            }
        }
        let modules = script_records::selected_modules(input, budget)?;
        let lists = history.as_ref().map(History::lists);
        let mut cbs = DisplayCbs::live(input, lists.as_ref(), &host, OsEntropy, None, budget)?;
        DisplayReads::observe(reads, &mut cbs);
        let mut trigger = crate::native_generation::trigger_input(input, &modules, budget)?;
        if let Some(history) = history {
            load_trigger(&mut trigger, input, &modules, &history, reads, budget)?;
            cbs.set_history(history, None);
        }
        // Both the trigger and its CBS already have a detached full history including the reply.
        trigger.transient_display = true;
        LiveText::run_trigger(trigger, &mut cbs, text, untold, budget)
    }
}

/// What a listener's CBS reads: the row's display context over the variables the listener sees.
struct ListenerCbs { cbs: DisplayCbs<OsEntropy>, observe: VariableObserver }

struct ObservedVariables<'a> { variables: &'a mut dyn TextVariables, observe: &'a VariableObserver }

impl ObservedVariables<'_> {
    fn note(&self, key: Option<&Text>) {
        match key {
            Some(key) => (self.observe)(Some(&key.units().collect::<Vec<_>>())),
            None => (self.observe)(Some(&"undefined".encode_utf16().collect::<Vec<_>>())),
        }
    }
}

impl TextVariables for ObservedVariables<'_> {
    fn get(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Text, StageError> { self.note(key); self.variables.get(key, budget) }
    fn get_value(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Value, StageError> { self.note(key); self.variables.get_value(key, budget) }
    fn set(&mut self, key: Option<&Text>, value: Option<&Text>, budget: &Budget) -> Result<(), StageError> { self.variables.set(key, value, budget) }
}

impl TextProcessor for ListenerCbs {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        (&mut self.cbs).process(input, context, budget)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> { (&mut self.cbs).apply(effect, budget) }
}

impl ScopedTextProcessor for ListenerCbs {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        let mut variables = ObservedVariables { variables: scope.variables, observe: &self.observe };
        (&mut self.cbs).process_scoped(input, context, TextScope { variables: &mut variables, trigger_id: scope.trigger_id }, budget)
    }
    fn local_date(&self) -> Option<&dyn LocalDate> { self.cbs.local_date() }
}

/// Where a pass runs its row's Lua listeners.
pub(crate) struct DisplayListeners {
    pub(crate) engine: Arc<DisplayLua>,
    pub(crate) row: ListenerRow,
    /// When the view asked for the display.
    pub(crate) requested: f64,
    /// The display's cancellation.
    pub(crate) cancel: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Pending { Lua, Plugin, Avatar }

enum PassKind {
    Capture { scripts: Box<DisplayScripts<OsEntropy>>, input: Box<PromptInput>, trigger: Option<Box<DetachedTrigger>> },
    Live(Box<LiveDisplayScripts<OsEntropy>>),
}

/// One row, retained until the sanitized style pass has observed the same history and host writes.
pub(crate) struct DisplayPass {
    kind: PassKind,
    reads: Arc<Mutex<DisplayReads>>,
    pending: Option<Pending>,
    /// None leaves the listeners to the page.
    listeners: Option<DisplayListeners>,
    listening: Option<Listening>,
    variables: Vec<WireVariable>,
    timed_out: bool,
    /// The page has answered a step or a listener has run here, and neither runs again.
    ran: bool,
}

impl DisplayPass {
    pub(crate) fn new(records: DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost, previous_id: Option<Text>,
        live: bool, budget: &Budget) -> Result<Self, StageError> {
        let reads;
        let kind = if live {
            let mut pass = LiveDisplayScripts::new(records, host, scripts, previous_id, OsEntropy, budget)?;
            reads = pass.runner.processor().reads.clone();
            // A display trigger can also read variables directly, outside CBS.
            if !scripts.display_recovery && pass.live.display_trigger { reads.lock().unwrap().untracked = true; }
            PassKind::Live(Box::new(pass))
        } else {
            let mut pass = DisplayScripts::new(&records, host, scripts, OsEntropy, budget)?;
            reads = Arc::default();
            DisplayReads::observe(&reads, pass.cbs());
            let trigger = if !scripts.display_recovery && pass.live.display_trigger {
                Some(Box::new(DetachedTrigger { messages: records.messages, history: records.history, host: host.clone() }))
            } else { None };
            PassKind::Capture { scripts: Box::new(pass), input: Box::new(records.input), trigger }
        };
        Ok(Self { kind, reads, pending: None, listeners: None, listening: None, variables: Vec::new(), timed_out: false, ran: false })
    }

    /// Runs the row's Lua listeners here. The records have to load their own messages.
    pub(crate) fn with_listeners(mut self, listeners: DisplayListeners) -> Self {
        self.listeners = Some(listeners);
        self
    }

    pub(crate) fn input(&mut self) -> &PromptInput {
        match &mut self.kind {
            PassKind::Capture { input, .. } => input,
            PassKind::Live(pass) => &pass.runner.processor().input,
        }
    }

    /// The conversation the pass reads from the store.
    pub(crate) fn history(&mut self) -> Option<&History> {
        match &mut self.kind { PassKind::Capture { scripts, .. } => scripts.cbs(), PassKind::Live(pass) => pass.cbs() }.history()
    }

    pub(crate) fn start(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget)
        -> Result<Step<DisplayScriptOutput>, StageError> {
        let step = match &mut self.kind {
            PassKind::Live(pass) => {
                let step = pass.start(row, text, budget);
                return self.settle(Some(step), budget);
            }
            PassKind::Capture { scripts, input, trigger } => {
                let (mut replacement, mut skipped, untold) = (None, Vec::new(), Untold::default());
                if matches!(row, DisplayScriptRow::Transient(_)) && (trigger.is_some() || scripts.live.names.contains(&"repeat-back")) {
                    let processor = scripts.runner.processor();
                    if processor.prepared.as_ref().is_some_and(|p| p.total != processor.messages.len()) {
                        return Err(StageError::Unsupported("history-unprepared".into()));
                    }
                }
                let leaves_out = |error: &StageError, lazy: bool| lazy && !matches!(error, StageError::Cancelled);
                if let (DisplayScriptRow::Transient(message), Some(detached)) = (row, trigger.take()) {
                    let lazy = detached.history.is_some();
                    self.reads.lock().unwrap().untracked = true;
                    replacement = match detached.run(input, message, text, &self.reads, &untold, budget) {
                        Err(error) if leaves_out(&error, lazy) => {
                            skipped.push("display-trigger");
                            None
                        }
                        replacement => replacement?,
                    };
                }
                let text = replacement.as_ref().unwrap_or(text);
                if scripts.live.names.contains(&"repeat-back") && scripts.history.is_some() {
                    if let Some(index) = scripts.row_index(row) { DisplayReads::repeat_back(&self.reads, index); }
                }
                let mut output = match scripts.run(row, text, budget) {
                    Err(error) if leaves_out(&error, scripts.history.is_some()) => {
                        DisplayScriptOutput::without_scripts(text.copy(budget)?, &error)
                    }
                    output => output?,
                };
                skipped.append(&mut output.skipped);
                output.skipped = skipped;
                output.untold.append(&untold);
                Step::Done(output)
            }
        };
        Ok(self.report(step))
    }

    // Goes on from a step, or from the running listeners, to the next request the page answers.
    fn settle(&mut self, mut step: Option<Result<Step<DisplayScriptOutput>, StageError>>, budget: &Budget)
        -> Result<Step<DisplayScriptOutput>, StageError> {
        loop {
            match step.take() {
                Some(Err(error)) => return self.leave_out(error, budget),
                Some(Ok(Step::NeedsHost(HostRequest::Lua { trigger, mode, payload, .. }))) if self.listeners.is_some() => {
                    self.listening = match self.listen(trigger, mode, payload, budget) {
                        Err(StageError::Cancelled) => return Err(StageError::Cancelled),
                        listening => listening.ok().flatten(),
                    };
                }
                Some(Ok(step)) => return Ok(self.report(step)),
                None => {}
            }
            let (value, effects) = match self.listening.as_mut().map(Listening::next) {
                Some(Progress::Avatar { persona }) => return Ok(self.report(Step::NeedsHost(HostRequest::Page(PageCall::GetMainImage { persona })))),
                Some(Progress::Cancelled) => return Err(StageError::Cancelled),
                Some(Progress::Done(heard)) => {
                    self.ran = true;
                    self.timed_out = heard.timed_out;
                    (heard.value, (heard.effects, heard.skipped))
                }
                None => (None, (Vec::new(), true)),
            };
            self.listening = None;
            step = Some(self.heard(value, effects.0, effects.1, budget));
        }
    }

    fn listen(&mut self, trigger: risunest_ir::stage::LuaTrigger, mode: risunest_ir::stage::LuaMode, payload: Value, budget: &Budget)
        -> Result<Option<Listening>, StageError> {
        let (PassKind::Live(pass), Some(listeners)) = (&mut self.kind, &self.listeners) else { return Ok(None) };
        let live = pass.runner.processor();
        let Some(rows) = live.cbs.history().cloned() else { return Ok(None) };
        let snapshot = rows.stored().lua(&live.input)?;
        let own = display::budget(listeners.cancel.clone())?;
        let mut view = LuaView::default();
        if let Some(state) = live.input.conversation.get(b"scriptstate", budget)? {
            view.effects.push(Effect::ChatField { field: Text::from_str("scriptstate", &own)?, value: copy(state, &own)? });
        }
        let observe = DisplayReads::observer(&self.reads);
        // A listener reads the conversation through its own calls.
        self.reads.lock().unwrap().history.note(HistoryRead::All);
        let owner = live.input.character.get(b"chaId", budget)?.unwrap_or(&Value::Undefined).stored_text(budget)?;
        Ok(listeners.engine.listen(Listen {
            request: HostRequest::Lua { trigger, mode, payload, view },
            owner: owner.as_ref().map(lossy).unwrap_or_default(),
            triggers: listener_codes(&live.input, &live.modules, budget)?,
            snapshot, processor: Box::new(ListenerCbs { cbs: live.cbs.clone(), observe: observe.clone() }), budget: own, rows, observe,
            requested: listeners.requested, row: listeners.row.clone(),
        }))
    }

    // `runLuaEditTriggerBatch` stores the writes of the batch whatever ended it.
    fn heard(&mut self, value: Option<Value>, effects: Vec<Effect>, skipped: bool, budget: &Budget) -> Result<Step<DisplayScriptOutput>, StageError> {
        let PassKind::Live(pass) = &mut self.kind else { return Err(StageError::Invalid("display-reply".into())) };
        let live = pass.runner.processor();
        if skipped { live.skipped.push("lua"); }
        self.variables = written(&live.input.conversation, &effects, budget)?;
        let mut writes = Vec::new();
        for effect in &effects {
            if let Effect::ChatVariable { name, value } = effect { writes.push(Effect::ChatVariable { name: name.copy(budget)?, value: copy(value, budget)? }); }
        }
        let value = match value {
            Some(Value::Text(text)) => {
                live.latest = Some(text.copy(budget)?);
                Value::Text(text.copy(budget)?)
            }
            _ => Value::Undefined,
        };
        pass.resume(HostReply::Lua(LuaReply { value, effects: writes, stop_sending: false }), budget)
    }

    // A failed step is left out of the display.
    fn leave_out(&mut self, error: StageError, budget: &Budget) -> Result<Step<DisplayScriptOutput>, StageError> {
        let PassKind::Live(pass) = &mut self.kind else { return Err(error) };
        let live = pass.runner.processor();
        // A failed read of the store ends the pass, for the page to ask again while that repeats nothing.
        if !(self.ran || live.leaves_out(&error)) || budget.check().is_err() { return Err(error); }
        let Some(text) = live.latest.take() else { return Err(error) };
        Ok(self.report(Step::Done(DisplayScriptOutput::without_scripts(text, &error))))
    }

    /// The writes the listeners made that no answer has carried yet.
    pub(crate) fn take_variables(&mut self) -> Vec<WireVariable> { std::mem::take(&mut self.variables) }

    pub(crate) fn resume(&mut self, reply: WireScriptReply, budget: &Budget) -> Result<Step<DisplayScriptOutput>, StageError> {
        let PassKind::Live(pass) = &mut self.kind else { return Err(StageError::Invalid("display-reply".into())) };
        let pending = self.pending.take();
        self.ran = true;
        let (kind, text, variables) = match reply {
            WireScriptReply::Lua { text, variables } => (Pending::Lua, text, variables),
            WireScriptReply::Plugin { text, variables } => (Pending::Plugin, text, variables),
            WireScriptReply::Avatar { text, error } => {
                let (Some(Pending::Avatar), Some(listening)) = (pending, &mut self.listening) else { return Err(StageError::Invalid("display-reply".into())) };
                match (text, error) {
                    (_, Some(error)) => listening.answer(Err(&error.text(budget)?))?,
                    (text, None) => listening.answer(Ok(&text.unwrap_or(WireText::Text(String::new())).text(budget)?))?,
                }
                return self.settle(None, budget);
            }
        };
        if pending != Some(kind) { return Err(StageError::Invalid("display-reply".into())); }
        let lua = kind == Pending::Lua;
        let value = Value::Text(text.text(budget)?);
        if let Some(latest) = &mut pass.runner.processor().latest { *latest = text.text(budget)?; }
        let mut effects = Vec::new();
        for (name, value) in variables {
            let value = match value { Some(text) => Value::Text(text.text(budget)?), None => Value::Undefined };
            let effect = Effect::ChatVariable { name: name.text(budget)?, value };
            if lua { effects.push(effect); } else { pass.runner.processor().apply(&effect, budget)?; }
        }
        let reply = if lua {
            HostReply::Lua(LuaReply { value, effects, stop_sending: false })
        } else { HostReply::Value(value) };
        let step = pass.resume(reply, budget);
        self.settle(Some(step), budget)
    }

    fn report(&mut self, mut step: Step<DisplayScriptOutput>) -> Step<DisplayScriptOutput> {
        match &mut step {
            Step::NeedsHost(request) => {
                let pending = match request {
                    HostRequest::Lua { .. } => Pending::Lua,
                    HostRequest::Page(_) => Pending::Avatar,
                    _ => Pending::Plugin,
                };
                // The page's listeners and hooks read the conversation where no observer sees it.
                if pending != Pending::Avatar { self.reads.lock().unwrap().history.note(HistoryRead::All); }
                self.pending = Some(pending);
            }
            Step::Done(output) => {
                output.reads = self.take_reads();
                output.variables = self.take_variables();
                output.timed_out = self.timed_out;
                output.dynamic_assets = match &mut self.kind {
                    PassKind::Live(pass) => {
                        let text = pass.runner.processor();
                        output.untold.append(&text.untold);
                        let mut skipped = std::mem::take(&mut text.skipped);
                        skipped.append(&mut output.skipped);
                        output.skipped = skipped;
                        pass.dynamic_assets
                    }
                    PassKind::Capture { scripts, .. } => scripts.dynamic_assets,
                };
            }
        }
        step
    }

    pub(crate) fn take_reads(&mut self) -> WireReads { DisplayReads::take(&self.reads) }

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
                pass.cbs().styles(payloads, &row, return_css_error, || Ok(Some(Default::default())), budget)
            }
            PassKind::Capture { scripts, .. } => {
                let processor = scripts.runner.processor();
                let DisplayText { cbs, messages, prepared, lazy, index, role, first_message } = processor;
                let row = DisplayRow { index: *index, role: role.as_deref(), first_message: *first_message };
                cbs.styles(payloads, &row, return_css_error,
                    || if *lazy { Ok(None) } else { history(messages, prepared.as_ref(), budget).map(Some) }, budget)
            }
        }
    }
}

#[cfg(test)]
#[path = "render_display_regex_tests.rs"]
pub(crate) mod tests;
