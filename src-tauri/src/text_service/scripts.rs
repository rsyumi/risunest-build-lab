//! The `editprocess` pass of `processScriptFull` over one text. The page runs its plugin hooks before it.

use super::cbs::{message_time, CbsOptions, Draws, StageText, TextCbs};
use super::records::{Stored, TextRecords, TextTarget};
use super::{optional, MessageTime, TextHost};
use crate::render_display::WireText;
use crate::render_display_cbs::DisplayReadError;
use crate::script_records;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{CbsConditions, ConversationRead, Effect, HostReply, HostRequest, MessageEdit, ScriptMode, ScriptRequest,
    ScriptRunner, StageError, Step};
use risunest_ir::{Budget, Value};
use risunest_records::{character::Character, conversation::Conversation, modules::strict_equals, root::copy};
use risunest_regex::cache::ResultLimits;
use risunest_regex::runner::{Runner, ScriptRunnerConfig};
use serde::{Deserialize, Serialize};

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

pub(super) fn run<R: Rng + Send>(stored: &mut impl Stored, request: &TextScriptsRequest, rng: R, budget: &Budget)
    -> Result<TextScriptsReply, DisplayReadError> {
    let index = request.index.unwrap_or(-1);
    let mut records = TextRecords::read(stored, &request.target, &[index], budget)?;
    let options = CbsOptions { consistent_char: false, tokenize_accurate: false };
    let mut cbs = TextCbs::new(&records, &request.host, options, Draws::new(rng, Vec::new()), budget)?;
    if let Some(time) = &request.message_time { cbs.set_message_time(time); }
    let modules = script_records::selected_modules(&records.input, budget)?;
    let mut config = ScriptRunnerConfig::new(script_records::stored_scripts(&records.input, &modules, request.regex_excluded, budget)?);
    config.emotions = script_records::emotion_images(&records.input.character, budget)?;
    config.message_count = Some(records.total);
    let revision = records.revision;
    let time = message_time(&records, index, budget)?;
    let script = ScriptRequest {
        mode: ScriptMode::EditProcess, input: request.text.text(budget).map_err(StageError::from)?, chat_index: index,
        conditions: CbsConditions { first_message: request.first_message, chat_role: optional(&request.chat_role, budget)? },
    };
    let mut runner = Runner::new(config, StageText::new(cbs, &mut records, stored), ResultLimits::NORMAL);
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
