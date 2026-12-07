//! The regex pass of the native display render: `processScriptFull(char, data, 'editdisplay', chatID, cbsConditions,
//! { captureContext, cache: 'bypass', projectedChatID })` for a row the chat screen renders through a bounded parser
//! projection (`parserScriptContext` in `src/lib/ChatScreens/ChatBody.svelte`). The scripts are the stored preset,
//! character and module lists, their CBS runs through the display CBS context, and the pass writes nothing: the
//! `@@emo` matches come back to the caller.

use crate::render_display_cbs::{complete_history, DisplayCbs, DisplayHost, DisplayRecords, DisplayRow};
use crate::script_records;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{CbsConditions, ConversationRead, Effect, HostReply, HostRequest, ScriptMode, ScriptRequest, ScriptRunner,
    StageError, Step, TextContext, TextOutput, TextProcessor};
use risunest_ir::{Budget, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::modules::SelectedModules;
use risunest_records::root::{copy, is_text, Root};
use risunest_records::{preset::Preset, settings::Settings};
use risunest_regex::cache::ResultLimits;
use risunest_regex::directives;
use risunest_regex::runner::{Runner, ScriptRunnerConfig};
use risunest_regex::script;
use serde::Deserialize;
use std::borrow::Cow;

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
    /// `(name, image)` of each `@@emo` match in order: the entries `recordScriptEmotion` adds for the character.
    pub(crate) emotions: Vec<(Text, Text)>,
}

/// The `Unsupported` a stored row or the greeting answers when [`live_dependencies`] finds anything: TypeScript renders
/// it through the complete projection and the live script branch.
pub(crate) const LIVE: &str = "display-live";

fn starts_with(value: &[u16], prefix: &str) -> bool {
    let prefix: Vec<u16> = prefix.encode_utf16().collect();
    value.starts_with(&prefix)
}

/// `collectLiveChatParserUnsafeDependencies` (`src/ts/selectedConversationLiveParserProjection.ts`) over what the chat
/// screen feeds it, with its names and order: `lua` for a trigger of the character or a selected module whose first
/// effect is `triggerlua`, `display-trigger` for one of type `display`, `plugin-v2` for the request's `editdisplay`
/// plugin hook count, then `inject` and `repeat-back` for an `editdisplay` plan entry of the preset, character and
/// module scripts that injects or repeats back, read without the startup exclusion as TypeScript reads them.
pub(crate) fn live_dependencies(input: &PromptInput, modules: &SelectedModules, plugin_edit_display: usize, budget: &Budget)
    -> Result<Vec<&'static str>, StageError> {
    let mut triggers = Vec::new();
    if let Some(list) = input.character.get(b"triggerscript", budget)? { triggers.extend(list.stored_list().iter()); }
    for module in modules.records() {
        if let Some(list) = module.get(b"trigger", budget)? { triggers.extend(list.stored_list().iter()); }
    }
    let (mut lua, mut display) = (false, false);
    for trigger in triggers {
        budget.work(1)?;
        let first = match trigger.get(b"effect", budget)?.and_then(Value::array) {
            Some([first, ..]) => first.get(b"type", budget)?,
            _ => None,
        };
        lua |= is_text(first, "triggerlua");
        display |= is_text(trigger.get(b"type", budget)?, "display");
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
    Ok(dependencies)
}

/// The CBS of one row's pass: the display CBS context over the conversation as the row's projection holds it.
struct DisplayText<R> {
    cbs: DisplayCbs<R>,
    /// The stored messages, then the transient reply during its pass.
    messages: Vec<Value>,
    index: Option<usize>,
    role: Option<String>,
    first_message: bool,
}

impl<R: Rng + Send> TextProcessor for DisplayText<R> {
    fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        let history = complete_history(&self.messages, budget)?;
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

/// The `editdisplay` regex pass over one conversation's rows: the scripts, the display CBS context and the static check
/// are read once, then [`DisplayScripts::run`] renders a row.
pub(crate) struct DisplayScripts<R> {
    runner: Runner<DisplayText<R>>,
    live: Vec<&'static str>,
    stored: usize,
    /// What `@@repeat_back` reads before the first message: `firstMessage` for `fmIndex` -1 or missing (as the display
    /// CBS reads it), else `alternateGreetings[fmIndex]`, from the captured character.
    greeting: Value,
}

impl<R: Rng + Send> DisplayScripts<R> {
    pub(crate) fn new(records: &DisplayRecords, host: &DisplayHost, scripts: &DisplayScriptHost, rng: R, budget: &Budget)
        -> Result<Self, StageError> {
        let input = &records.input;
        let modules = script_records::selected_modules(input, budget)?;
        let live = live_dependencies(input, &modules, scripts.plugin_edit_display, budget)?;
        let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
        let mut config = ScriptRunnerConfig::new(script_records::stored_scripts(input, &modules, scripts.regex_excluded, budget)?);
        config.capture_context = true;
        config.display_recovery = scripts.display_recovery;
        // The captured character is always a `character`, so a group's emotion images count too.
        config.emotions = script_records::emotion_images(&input.character, budget)?;
        let assets = input.character.get(b"additionalAssets", budget)?.and_then(Value::array).is_some_and(|assets| !assets.is_empty());
        config.dynamic_assets = settings.truthy("dynamicAssets", budget)? && assets;
        config.dynamic_assets_edit_display = settings.truthy("dynamicAssetsEditDisplay", budget)?;
        // The bounded context passes `cache: 'bypass'`, so no display pass reads or fills the result cache.
        config.result_cache = false;
        let character = &input.character;
        let greeting = match input.conversation.get(b"fmIndex", budget)? {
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
        let messages = records.messages.iter().map(|row| copy(row, budget)).collect::<Result<Vec<_>, _>>()?;
        let stored = messages.len();
        let text = DisplayText { cbs: DisplayCbs::new(records, host, rng, budget)?, messages, index: None, role: None, first_message: false };
        Ok(Self { runner: Runner::new(config, text, ResultLimits::NORMAL), live, stored, greeting })
    }

    /// What [`live_dependencies`] found for the conversation.
    pub(crate) fn live_dependencies(&self) -> &[&'static str] { &self.live }

    /// The display CBS context the pass parses with, which the style pass of the same row shares.
    pub(crate) fn cbs(&mut self) -> &mut DisplayCbs<R> { &mut self.runner.processor().cbs }

    /// The pass over `text`, the row's display text. For a transient reply without display recovery TypeScript runs the
    /// `display` triggers over the projection first, so `text` is what they left. A stored row or the greeting declines as
    /// [`LIVE`] when [`live_dependencies`] finds anything.
    pub(crate) fn run(&mut self, row: DisplayScriptRow<'_>, text: &Text, budget: &Budget) -> Result<DisplayScriptOutput, StageError> {
        let (chat_index, transient) = match row {
            DisplayScriptRow::Stored(index) if index < self.stored => (index as i64, false),
            DisplayScriptRow::Stored(_) => return Err(StageError::Invalid(Cow::Borrowed("display-row"))),
            DisplayScriptRow::Greeting => (-1, false),
            DisplayScriptRow::Transient(_) => (self.stored as i64, true),
        };
        if !transient && !self.live.is_empty() { return Err(StageError::Unsupported(Cow::Borrowed(LIVE))); }
        let processor = self.runner.processor();
        if let DisplayScriptRow::Transient(message) = row { processor.messages.push(copy(message, budget)?); }
        let (role, first_message) = match row {
            DisplayScriptRow::Greeting => (Some(String::from("char")), true),
            _ => (role_text(processor.messages.get(chat_index as usize), budget)?, false),
        };
        processor.index = usize::try_from(chat_index).ok();
        processor.role = role;
        processor.first_message = first_message;
        let result = self.pass(chat_index, text, budget);
        self.runner.processor().messages.truncate(self.stored);
        result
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
                    let reply = match self.repeat_back_source(chat_index, budget) {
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
        let report = self.runner.report();
        let mut emotions = Vec::new();
        for event in &report.emotions {
            if let Some(image) = &event.image { emotions.push((event.name.copy(budget)?, image.copy(budget)?)); }
        }
        Ok(DisplayScriptOutput { text: output.text, emotions })
    }

    /// `lastChat` of a `@@repeat_back` at `chat_index`: the `data` of the nearest earlier row with that row's role, else
    /// the greeting. A row past the end is the TypeError TypeScript throws, which skips the rule.
    fn repeat_back_source(&mut self, chat_index: i64, budget: &Budget) -> Result<Value, StageError> {
        let greeting = copy(&self.greeting, budget)?;
        let messages = &self.runner.processor().messages;
        let Some(current) = usize::try_from(chat_index).ok().and_then(|index| messages.get(index)) else { return Ok(Value::Undefined) };
        let role = current.get(b"role", budget)?;
        for row in messages[..chat_index as usize].iter().rev() {
            budget.work(1)?;
            if same_role(row.get(b"role", budget)?, role) {
                return Ok(row.get(b"data", budget)?.map(|data| copy(data, budget)).transpose()?.unwrap_or(Value::Undefined));
            }
        }
        Ok(greeting)
    }
}

#[cfg(test)]
#[path = "render_display_regex_tests.rs"]
mod tests;
