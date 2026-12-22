//! The `editprocess` pass of `processScriptFull` over one text, and the `editdisplay` pass over a text that belongs to no
//! message. The page runs its plugin hooks before the scripts.

use super::cbs::{message_time, CbsOptions, Draws, StageText, TextCbs, TriggerText};
use super::records::{Stored, TextRecords, TextTarget};
use super::{optional, MessageTime, TextHost};
use crate::render_display::WireText;
use crate::render_display_cbs::DisplayReadError;
use crate::script_records;
use risunest_ir::rng::{OsEntropy, Rng};
use risunest_ir::stage::{CbsConditions, ConversationRead, Effect, HostReply, HostRequest, MessageEdit, ScriptMode, ScriptRequest,
    ScriptRunner, StageError, Step, TokenCounter, TokenInput, TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_records::modules::{strict_equals, SelectedModules};
use risunest_records::root::{copy, is_text};
use risunest_records::{character::Character, conversation::Conversation};
use risunest_regex::cache::ResultLimits;
use risunest_regex::engine::JsPatternEngine;
use risunest_regex::runner::{Runner, ScriptRunnerConfig};
use risunest_triggers::{input::RandomIds, runner::TriggerRun};
use serde::{Deserialize, Serialize};

/// The part of an `editdisplay` pass that a request runs: the `display` triggers of the selected character and modules,
/// then the scripts of the preset and the modules. The page's plugin hooks run between the two.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum DisplayPart { All, Triggers, Scripts }

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextScriptsRequest {
    #[serde(default)]
    pub(super) target: TextTarget,
    host: TextHost,
    text: WireText,
    /// The absolute index of the message the text belongs to.
    index: Option<i64>,
    first_message: Option<bool>,
    chat_role: Option<WireText>,
    /// `isStartupExcluded('regex')`: only the character's scripts run.
    #[serde(default)]
    regex_excluded: bool,
    message_time: Option<MessageTime>,
    /// Runs `editdisplay` instead, for no character of its own: the scripts of the selected one are not read.
    display: Option<DisplayPart>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", untagged)]
pub enum TextScriptsReply {
    Text {
        revision: i64,
        text: WireText,
        /// `message[index].data = data` of each `@@inject`, in order; the store has none of them.
        edits: Vec<(usize, WireText)>,
        /// `(name, image)` of each `@@emo` match.
        emotions: Vec<(WireText, WireText)>,
        /// A rule past the search limits was skipped, as TS skips one that times out.
        skipped: bool,
    },
    /// The pass shows the locale time of this timestamp. Send it again with `messageTime`.
    MessageTimes { message_times: Vec<(usize, f64)> },
}

/// What `@@repeat_back` matches: the previous message with the role of `chat_index`, else the selected greeting.
fn repeat_back<S: Stored, R: Rng + Send>(text: &mut StageText<'_, S, R>, chat_index: i64, budget: &Budget) -> Result<Value, DisplayReadError> {
    let index = usize::try_from(chat_index).unwrap_or_default();
    if index > 0 {
        let rows = text.records.read_all(text.stored, budget)?;
        let Some(row) = rows.get(index) else { return Ok(Value::Undefined) };
        let role = row.get(b"role", budget).map_err(StageError::from)?.unwrap_or(&Value::Undefined);
        for earlier in rows[..index].iter().rev() {
            budget.work(1).map_err(StageError::from)?;
            if strict_equals(earlier.get(b"role", budget).map_err(StageError::from)?.unwrap_or(&Value::Undefined), role) {
                return Ok(copy(earlier.get(b"data", budget).map_err(StageError::from)?.unwrap_or(&Value::Undefined), budget)?);
            }
        }
    }
    let input = &text.records.input;
    let greeting = Character::new(&input.character)?.greeting(Conversation::new(&input.conversation)?.greeting_index(budget)?, budget)?;
    Ok(greeting.map_or(Ok(Value::Undefined), |greeting| copy(greeting, budget))?)
}

/// The first message that the triggers of a display run read, or `None` when none of them can run. Only an `exists`
/// condition reads messages outside CBS: the last `depth` of them, or all for a depth that names no last ones.
fn display_history(character: &Value, modules: &SelectedModules, total: usize, budget: &Budget) -> Result<Option<usize>, StageError> {
    let mut lists = vec![character.get(b"triggerscript", budget)?];
    for module in modules.records() { lists.push(module.get(b"trigger", budget)?); }
    let mut first = None;
    for trigger in lists.into_iter().flatten().flat_map(Value::stored_list) {
        budget.work(1)?;
        let effect = trigger.get(b"effect", budget)?.and_then(|effects| effects.stored_list().first());
        let kind = effect.map(|effect| effect.get(b"type", budget)).transpose()?.flatten();
        // A trigger that starts with code runs for every event.
        if !is_text(trigger.get(b"type", budget)?, "display") && !is_text(kind, "triggerlua") && !is_text(kind, "triggercode") { continue; }
        let first = first.get_or_insert(total);
        for condition in trigger.get(b"conditions", budget)?.unwrap_or(&Value::Undefined).stored_list() {
            if !is_text(condition.get(b"type", budget)?, "exists") { continue; }
            let depth = condition.get(b"depth", budget)?.map(|depth| depth.stored_number(budget)).transpose()?.flatten();
            *first = depth.filter(|depth| *depth >= 1.0).map_or(0, |depth| (*first).min(total.saturating_sub(depth as usize)));
        }
    }
    Ok(first)
}

/// A display trigger counts no tokens.
struct NoTokens;

impl TokenCounter for NoTokens {
    fn count(&mut self, _: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> { Err(StageError::Invalid("display-host".into())) }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> { Err(StageError::Invalid("display-host".into())) }
}

/// `runTrigger(character, 'display', { displayMode: true, displayData })` with the selected character. `None` keeps the text.
fn display_triggers<S: Stored, R: Rng + Send>(text: &mut StageText<'_, S, R>, modules: &SelectedModules, host: &TextHost, shown: &Text,
    budget: &Budget) -> Result<Option<Text>, DisplayReadError> {
    let Some(first) = display_history(&text.records.input.character, modules, text.records.total, budget)? else { return Ok(None) };
    let mut input = crate::native_generation::trigger_input(&text.records.input, modules, budget)?;
    let mut messages = OwnedVec::new(budget).map_err(StageError::from)?;
    if first < text.records.total {
        for row in text.records.read_from(first, text.stored, budget)? { messages.push(row).map_err(StageError::from)?; }
    }
    input.messages = Value::Array(messages);
    input.history_start = first;
    input.previous_trigger_id = optional(&host.trigger_id, budget)?;
    let request = TriggerRequest {
        mode: TriggerMode::Display, display_mode: true, display: Some(shown.copy(budget).map_err(StageError::from)?), manual_name: None,
        trigger_id: None, temp_vars: None, cbs_variables: TriggerCbsVariables::Conversation,
    };
    let draws = text.cbs.draws();
    let step = TriggerRun::new(input, TriggerText(&mut *text), NoTokens, JsPatternEngine::default(), draws, RandomIds(OsEntropy)).run(request, budget);
    match step {
        Ok(Step::Done(output)) if output.effects.is_empty() => Ok(output.display),
        Ok(_) => Err(StageError::Invalid("display-trigger".into()).into()),
        // `processScriptFull` goes on with the text it has when `runTrigger` throws.
        Err(StageError::Invalid(_) | StageError::Limit(_)) => Ok(None),
        Err(error) => Err(text.error(error)),
    }
}

pub(super) fn run<R: Rng + Send>(stored: &mut impl Stored, request: &TextScriptsRequest, rng: R, budget: &Budget)
    -> Result<TextScriptsReply, DisplayReadError> {
    let index = request.index.unwrap_or(-1);
    let mut records = TextRecords::read(stored, &request.target, &[index], budget)?;
    if request.display.is_some() {
        let none = Value::Array(OwnedVec::new(budget).map_err(StageError::from)?);
        records.input.character.define(Text::from_str("customscript", budget).map_err(StageError::from)?, none, budget).map_err(StageError::from)?;
    }
    let options = CbsOptions { consistent_char: false, tokenize_accurate: false };
    let mut cbs = TextCbs::new(&records, &request.host, options, Draws::new(rng, Vec::new()), budget)?;
    if let Some(time) = &request.message_time { cbs.set_message_time(time); }
    let modules = script_records::selected_modules(&records.input, budget)?;
    let mut config = ScriptRunnerConfig::new(script_records::stored_scripts(&records.input, &modules, request.regex_excluded, budget)?);
    if request.display.is_none() { config.emotions = script_records::emotion_images(&records.input.character, budget)?; }
    config.message_count = Some(records.total);
    let revision = records.revision;
    let time = message_time(&records, index, budget)?;
    let mut input = request.text.text(budget).map_err(StageError::from)?;
    let mut text = StageText::new(cbs, &mut records, stored);
    // Without a character `runTrigger` throws.
    if matches!(request.display, Some(DisplayPart::All | DisplayPart::Triggers)) && text.records.character_id.is_some() {
        if let Some(shown) = display_triggers(&mut text, &modules, &request.host, &input, budget)? { input = shown; }
    }
    if request.display == Some(DisplayPart::Triggers) {
        budget.check().map_err(StageError::from)?;
        return Ok(TextScriptsReply::Text { revision, text: WireText::of(&input), edits: Vec::new(), emotions: Vec::new(), skipped: false });
    }
    let script = ScriptRequest {
        mode: if request.display.is_some() { ScriptMode::EditDisplay } else { ScriptMode::EditProcess }, input, chat_index: index,
        conditions: CbsConditions { first_message: request.first_message, chat_role: optional(&request.chat_role, budget)? },
    };
    let mut runner = Runner::new(config, text, ResultLimits::NORMAL);
    let mut step = runner.run(script, budget);
    while let Ok(Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index }))) = step {
        let source = repeat_back(runner.processor(), chat_index, budget)?;
        step = runner.resume(HostReply::Value(source), budget);
    }
    let needs_locale_time = step.is_err() && runner.processor().needs_locale_time;
    if let (true, None, Some(time)) = (needs_locale_time, &request.message_time, time) {
        return Ok(TextScriptsReply::MessageTimes { message_times: vec![(0, time)] });
    }
    let Step::Done(output) = step.map_err(|error| runner.processor().error(error))? else {
        return Err(StageError::Invalid("script-host".into()).into());
    };
    let skipped = runner.report().skipped.iter().any(|rule| matches!(rule.error, StageError::Limit(_)));
    let mut edits = Vec::new();
    for effect in &output.effects {
        let Effect::Message(MessageEdit::SetData { index, data: Value::Text(data) }) = effect else {
            return Err(StageError::Invalid("script-effect".into()).into());
        };
        edits.push((*index as usize, WireText::of(data)));
    }
    let emotions = runner.report().emotions.iter()
        .filter_map(|event| Some((WireText::of(&event.name), WireText::of(event.image.as_ref()?)))).collect();
    budget.check().map_err(StageError::from)?;
    Ok(TextScriptsReply::Text { revision, text: WireText::of(&output.text), edits, emotions, skipped })
}
