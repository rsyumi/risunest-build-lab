//! The conversation the response changes: how its effects apply, the messages it commits, and the reads it answers.

use super::ResponseEffect;
use crate::machine::invalid;
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{Effect, HostReply, MessageEdit, StageError};
use risunest_ir::{Budget, OwnedVec, Text, Value};
pub use risunest_records::edits::apply_conversation_effect;
pub(super) use risunest_records::edits::role_text;
use risunest_records::edits::{window_slice, window_splice_index};
use risunest_records::modules::strict_equals;
use risunest_records::root::{copy, nullish};

fn object(budget: &Budget) -> Result<Value, StageError> { Ok(Value::Object(OwnedVec::new(budget)?)) }

fn define(target: &mut Value, key: &str, value: Value, budget: &Budget) -> Result<(), StageError> {
    Ok(target.define(Text::from_str(key, budget)?, value, budget)?)
}

pub(super) fn property<'a>(value: &'a Value, key: &str, budget: &Budget) -> Result<Option<&'a Value>, StageError> {
    Ok(value.get(key.as_bytes(), budget)?)
}

pub(super) fn property_mut<'a>(value: &'a mut Value, key: &str, budget: &Budget) -> Result<Option<&'a mut Value>, StageError> {
    budget.work(1)?;
    let Value::Object(properties) = value else { return Ok(None) };
    for (name, value) in properties.as_mut_slice() {
        budget.work(name.len_units().min(key.len()).saturating_add(1))?;
        if name.equals_ascii(key.as_bytes()) { return Ok(Some(value)); }
    }
    Ok(None)
}

/// `chat.message`.
pub(super) fn messages<'a>(conversation: &'a Value, budget: &Budget) -> Result<&'a [Value], StageError> {
    match property(conversation, "message", budget)? {
        Some(Value::Array(messages)) => Ok(messages.as_slice()),
        _ => Err(invalid("conversation.message")),
    }
}

fn messages_mut<'a>(conversation: &'a mut Value, budget: &Budget) -> Result<&'a mut OwnedVec<Value>, StageError> {
    match property_mut(conversation, "message", budget)? {
        Some(Value::Array(messages)) => Ok(messages),
        _ => Err(invalid("conversation.message")),
    }
}

/// A message's `chatId` when it is a string; any other value reads as no id.
pub(super) fn message_id<'a>(message: &'a Value, budget: &Budget) -> Result<Option<&'a Text>, StageError> {
    Ok(match property(message, "chatId", budget)? { Some(Value::Text(id)) => Some(id), _ => None })
}

/// Applies one response effect to the stored conversation, in the order the stage returned them. An emotion changes
/// the `CharEmotion` store, not the conversation.
pub fn apply_effect(conversation: &mut Value, effect: &ResponseEffect, budget: &Budget) -> Result<(), StageError> {
    apply_window_effect(conversation, 0, effect, budget)
}

pub(super) fn apply_window_effect(conversation: &mut Value, history_start: usize, effect: &ResponseEffect,
    budget: &Budget) -> Result<(), StageError> {
    match effect {
        ResponseEffect::Conversation(effect) => risunest_records::edits::apply_window_conversation_effect(conversation, history_start, effect, budget),
        ResponseEffect::AppendMessage(message) => {
            let message = copy(message, budget)?;
            Ok(messages_mut(conversation, budget)?.push(message)?)
        }
        ResponseEffect::SetMessage { index, message } => {
            let message = copy(message, budget)?;
            let messages = messages_mut(conversation, budget)?;
            let slot = messages.as_mut_slice().get_mut(*index).ok_or_else(|| invalid("message-index"))?;
            *slot = message;
            Ok(())
        }
        ResponseEffect::Emotion(_) => Ok(()),
    }
}

/// What an output commit writes besides its data and role.
pub(super) struct Commit<'a> {
    pub saying: &'a Text,
    pub time: f64,
    pub generation_info: &'a Value,
    pub finish_reason: Option<&'a Text>,
    pub prompt_info: &'a Value,
    pub chat_id: &'a Text,
}

impl Commit<'_> {
    fn define_rest(&self, message: &mut Value, budget: &Budget) -> Result<(), StageError> {
        define(message, "saying", Value::Text(self.saying.copy(budget)?), budget)?;
        define(message, "time", Value::Number(self.time), budget)?;
        self.define_info(message, budget)?;
        define(message, "chatId", Value::Text(self.chat_id.copy(budget)?), budget)
    }

    fn define_info(&self, message: &mut Value, budget: &Budget) -> Result<(), StageError> {
        define(message, "generationInfo", with_finish_reason(self.generation_info, self.finish_reason, budget)?, budget)?;
        define(message, "promptInfo", copy(self.prompt_info, budget)?, budget)
    }

    /// `{ role, data, saying, time, generationInfo, promptInfo, chatId }`, the appended output.
    pub fn appended(&self, role: MessageRole, data: &Text, budget: &Budget) -> Result<Value, StageError> {
        let mut message = object(budget)?;
        define(&mut message, "role", Value::Text(role_text(role, budget)?), budget)?;
        define(&mut message, "data", Value::Text(data.copy(budget)?), budget)?;
        self.define_rest(&mut message, budget)?;
        Ok(message)
    }

    /// `{ ...snapshot, role: 'char', data, saying, time, generationInfo, promptInfo, chatId }`, the continued message.
    pub fn continued(&self, snapshot: &Value, data: &Text, budget: &Budget) -> Result<Value, StageError> {
        if !matches!(snapshot, Value::Object(_)) { return Err(invalid("message")); }
        let mut message = copy(snapshot, budget)?;
        define(&mut message, "role", Value::Text(Text::from_str("char", budget)?), budget)?;
        define(&mut message, "data", Value::Text(data.copy(budget)?), budget)?;
        self.define_rest(&mut message, budget)?;
        Ok(message)
    }

    /// `{ ...snapshot, data, generationInfo, promptInfo }`, the message a stream continues.
    pub fn extended(&self, snapshot: &Value, data: &Text, budget: &Budget) -> Result<Value, StageError> {
        let mut message = with_data(snapshot, data, budget)?;
        if !matches!(self.generation_info, Value::Undefined) { self.define_info(&mut message, budget)?; }
        Ok(message)
    }
}

/// `withFinishReason(info, reason)`.
fn with_finish_reason(info: &Value, reason: Option<&Text>, budget: &Budget) -> Result<Value, StageError> {
    let mut info = copy(info, budget)?;
    if let Some(reason) = reason.filter(|reason| reason.len_units() > 0) {
        let truncated = ["length", "max_output_tokens", "max_tokens", "MAX_TOKENS"].iter().any(|cut| reason.equals_ascii(cut.as_bytes()));
        define(&mut info, "stopReason", Value::Text(reason.copy(budget)?), budget)?;
        define(&mut info, "truncated", Value::Bool(truncated), budget)?;
    }
    Ok(info)
}

/// `{ ...snapshot, data }` (`commitData`).
pub(super) fn with_data(snapshot: &Value, data: &Text, budget: &Budget) -> Result<Value, StageError> {
    if !matches!(snapshot, Value::Object(_)) { return Err(invalid("message")); }
    let mut message = copy(snapshot, budget)?;
    define(&mut message, "data", Value::Text(data.copy(budget)?), budget)?;
    Ok(message)
}

/// `precomputedResponseVariants(message, values)` (`src/ts/responseVariants.ts:56-64`) for two or more values.
pub(super) fn with_variants(message: &Value, values: &[Text], budget: &Budget) -> Result<Value, StageError> {
    // `message.chatId ?? message.generationInfo?.generationId ?? 'response'`, stored as it is and read as a template
    // literal reads it in the candidate ids.
    let group = match property(message, "chatId", budget)? {
        Some(id) if !nullish(Some(id)) => Some(id),
        _ => match property(message, "generationInfo", budget)? {
            Some(info) if !nullish(Some(info)) => property(info, "generationId", budget)?.filter(|id| !nullish(Some(*id))),
            _ => None,
        },
    };
    let (group, prefix) = match group {
        // An object with its own `toString` key makes the template literal throw a TypeError.
        Some(id) => (copy(id, budget)?, id.to_text(budget).map_err(|_| invalid("responseVariants.groupId"))?),
        None => (Value::Text(Text::from_str("response", budget)?), Text::from_str("response", budget)?),
    };
    let mut candidates = OwnedVec::new(budget)?;
    let mut first = None;
    for (index, value) in values.iter().enumerate() {
        let mut id = prefix.copy(budget)?;
        id.append(&Text::from_str(&format!(":{index}"), budget)?)?;
        // `snapshotResponse([{ ...message, data }])`: the copy without `responseVariants`.
        let mut snapshot = with_data(message, value, budget)?;
        snapshot.take(b"responseVariants", budget)?;
        let mut list = OwnedVec::new(budget)?;
        list.push(snapshot)?;
        let mut candidate = object(budget)?;
        if first.is_none() { first = Some(id.copy(budget)?); }
        define(&mut candidate, "id", Value::Text(id), budget)?;
        define(&mut candidate, "messages", Value::Array(list), budget)?;
        candidates.push(candidate)?;
    }
    let mut variants = object(budget)?;
    define(&mut variants, "groupId", group, budget)?;
    define(&mut variants, "selectedId", Value::Text(first.ok_or_else(|| invalid("responseVariants"))?), budget)?;
    define(&mut variants, "candidates", Value::Array(candidates), budget)?;
    let mut result = copy(message, budget)?;
    define(&mut result, "responseVariants", variants, budget)?;
    Ok(result)
}

/// Gives each candidate of [`with_variants`] the information of its own result.
pub(super) fn inform_variants(message: &mut Value, info: &Value, reasons: &[Option<Text>], budget: &Budget) -> Result<(), StageError> {
    let missing = || invalid("responseVariants");
    let variants = property_mut(message, "responseVariants", budget)?.ok_or_else(missing)?;
    let Some(Value::Array(candidates)) = property_mut(variants, "candidates", budget)? else { return Err(missing()) };
    for (index, candidate) in candidates.as_mut_slice().iter_mut().enumerate() {
        let Some(Value::Array(messages)) = property_mut(candidate, "messages", budget)? else { return Err(missing()) };
        let reply = messages.as_mut_slice().first_mut().ok_or_else(missing)?;
        define(reply, "generationInfo", with_finish_reason(info, reasons.get(index).and_then(Option::as_ref), budget)?, budget)?;
    }
    Ok(())
}

pub struct RerollPlacement {
    pub start_index: f64,
    pub first_output_offset: Option<f64>,
}

/// Finds the new absolute start when the committed row is the first owned output.
pub fn tracked_reroll_placement(index: usize, start_index: f64, new_first: bool, first_offset: Option<f64>) -> Option<RerollPlacement> {
    let index = index as f64;
    let first_output_offset = new_first.then(|| (index - start_index).max(0.0));
    let offset = first_output_offset.or(first_offset)?;
    Some(RerollPlacement { start_index: (index - offset).max(0.0), first_output_offset })
}

fn entry<'a>(value: Option<&'a Value>, key: &Text) -> Option<&'a Value> {
    value.and_then(Value::object)?.iter().find(|(name, _)| name.equals(key)).map(|(_, value)| value)
}

/// Whether two values store the same JSON, whatever the order of their fields.
fn same_json(left: &Value, right: &Value, budget: &Budget) -> Result<bool, StageError> {
    budget.work(1)?;
    Ok(match (left, right) {
        (Value::Text(left), Value::Text(right)) => { budget.work(left.len_units())?; left.equals(right) }
        (Value::Array(left), Value::Array(right)) => {
            if left.as_slice().len() != right.as_slice().len() { return Ok(false); }
            for (left, right) in left.as_slice().iter().zip(right.as_slice()) { if !same_json(left, right, budget)? { return Ok(false); } }
            true
        }
        (Value::Object(left), Value::Object(right)) => {
            let stored = |fields: &OwnedVec<(Text, Value)>| fields.as_slice().iter().filter(|(_, value)| !matches!(value, Value::Undefined)).count();
            if stored(left) != stored(right) { return Ok(false); }
            for (name, value) in left.as_slice().iter().filter(|(_, value)| !matches!(value, Value::Undefined)) {
                budget.work(right.as_slice().len())?;
                let Some((_, other)) = right.as_slice().iter().find(|(key, _)| key.equals(name)) else { return Ok(false) };
                if !same_json(value, other, budget)? { return Ok(false); }
            }
            true
        }
        _ => strict_equals(left, right),
    })
}

/// Whether someone changed `row`, or it never was an output of the reroll that is running.
pub(super) fn edited_output(conversation: &Value, row: &Value, id: &Text, budget: &Budget) -> Result<bool, StageError> {
    let outputs = property(conversation, "rerollRecovery", budget)?.map(|recovery| property(recovery, "outputs", budget)).transpose()?.flatten();
    Ok(match entry(outputs, id) { Some(output) => !same_json(output, row, budget)?, None => true })
}

/// The row that a commit replaces.
pub(super) struct ReplacedOutput<'a> {
    pub id: &'a Text,
    /// It held an edit when the reply went on from it.
    pub edited: bool,
}

/// Tracks each owned output and keeps the start of recovery anchored to the first output's current position. The record
/// of an edited row keeps its text from before the edit, so a recovery does not take the row for its own.
pub(super) fn tracked_reroll(recovery: &Value, message: &Value, index: usize, replaced: Option<ReplacedOutput>, budget: &Budget)
    -> Result<Option<Value>, StageError> {
    if nullish(Some(recovery)) { return Ok(None); }
    let generating = matches!(property(recovery, "phase", budget)?, Some(Value::Text(phase)) if phase.equals_ascii(b"generating"));
    let Some(id) = property(message, "chatId", budget)?.filter(|id| id.truthy()) else { return Ok(None) };
    if !generating { return Ok(None); }
    let key = id.to_text(budget)?;
    let outputs_value = property(recovery, "outputs", budget)?;
    let outputs = outputs_value.and_then(Value::object);
    let first = property(recovery, "firstOutput", budget)?;
    let first_id = first.map(|first| property(first, "id", budget)).transpose()?.flatten();
    let recorded = match &replaced {
        Some(ReplacedOutput { id, edited: true }) => entry(outputs_value, id).map(|output| copy(output, budget)).transpose()?,
        _ => Some(copy(message, budget)?),
    };
    let moved = replaced.map(|replaced| replaced.id).filter(|id| !id.equals(&key)
        && matches!(first_id, Some(Value::Text(first)) if first.equals(id)));
    let mut updated = copy(recovery, budget)?;
    if let Some(moved) = moved {
        let mut kept = object(budget)?;
        for (name, output) in outputs.unwrap_or_default().iter().filter(|(name, _)| !name.equals(moved)) {
            kept.define(name.copy(budget)?, copy(output, budget)?, budget)?;
        }
        define(&mut updated, "outputs", kept, budget)?;
        if let Some(first) = property_mut(&mut updated, "firstOutput", budget)? { define(first, "id", copy(id, budget)?, budget)?; }
    }
    let start = match property(recovery, "startIndex", budget)? {
        Some(Value::Number(start)) => *start,
        _ => index as f64,
    };
    let new_first = !first.is_some_and(Value::truthy) && outputs.unwrap_or_default().is_empty();
    let first_offset = if let Some(first) = first.filter(|_| !new_first) {
        match (property(first, "id", budget)?, property(first, "offset", budget)?) {
            (Some(first_id), Some(Value::Number(offset))) if moved.is_some() || strict_equals(first_id, id) => Some(*offset),
            _ => None,
        }
    } else {
        None
    };
    if let Some(placement) = tracked_reroll_placement(index, start, new_first, first_offset) {
        if let Some(offset) = placement.first_output_offset {
            let mut first = object(budget)?;
            define(&mut first, "id", copy(id, budget)?, budget)?;
            define(&mut first, "offset", Value::Number(offset), budget)?;
            define(&mut updated, "firstOutput", first, budget)?;
        }
        define(&mut updated, "startIndex", Value::Number(placement.start_index), budget)?;
    }
    if let Some(recorded) = recorded {
        if outputs.is_none() { define(&mut updated, "outputs", object(budget)?, budget)?; }
        let outputs = property_mut(&mut updated, "outputs", budget)?.expect("reroll outputs");
        outputs.define(key, recorded, budget)?;
    }
    Ok(Some(updated))
}

const MISSING_ROLE: &str = "Cannot read properties of undefined (reading 'role')";

/// The stream's character slot is visible to scripts before the response is committed.
pub fn preview_repeat_back_source(conversation: &Value, character: &Value, budget: &Budget) -> Result<HostReply, StageError> {
    Ok(preview_repeat_back_row(conversation, character, false, budget)?.1)
}

/// Return the window position as well so a preview can overlay the current listener's writes.
pub fn preview_repeat_back_row(conversation: &Value, character: &Value, continuing: bool, budget: &Budget)
    -> Result<(Option<usize>, HostReply), StageError> {
    let rows = messages(conversation, budget)?;
    if let (true, Some((target, earlier))) = (continuing, rows.split_last()) {
        let role = property(target, "role", budget)?.unwrap_or(&Value::Undefined);
        return previous_source(conversation, character, earlier, role, budget);
    }
    let role = Value::Text(Text::from_str("char", budget)?);
    previous_source(conversation, character, rows, &role, budget)
}

/// A missing target denotes the virtual character slot of an ordinary stream. Positions are relative to the visible floor.
pub fn history_repeat_back(conversation: &Value, character: &Value, history: &dyn risunest_ir::history::HistorySource,
    target: Option<i64>, budget: &Budget) -> Result<(Option<usize>, HostReply), StageError> {
    use risunest_ir::history::Projection;
    let missing = || Ok((None, HostReply::Failed { message: Text::from_str(MISSING_ROLE, budget)? }));
    let role = |at| -> Result<Option<Value>, StageError> {
        let value = history.read(at, Projection::Field("role"), budget)?;
        if matches!(value, Value::Undefined) && !history.is_record(at, budget)?
            && nullish(Some(&history.read(at, Projection::Prompt, budget)?)) {
            return Ok(None);
        }
        Ok(Some(value))
    };
    let (end, target_role) = match target {
        None => (history.len(), Value::Text(Text::from_str("char", budget)?)),
        Some(index) if index <= 0 => return Ok((None, greeting_source(conversation, character, budget)?)),
        Some(index) => {
            let Some(at) = history.floor().checked_add(index as usize).filter(|&at| at < history.len()) else { return missing() };
            let Some(target_role) = role(at)? else { return missing() };
            (at, target_role)
        }
    };
    for at in (history.floor()..end).rev() {
        budget.work(1)?;
        let Some(current) = role(at)? else { return missing() };
        if strict_equals(&current, &target_role) {
            let data = history.read(at, Projection::Field("data"), budget)?;
            return Ok((Some(at - history.floor()), repeat_back_text(Some(&data), budget)?));
        }
    }
    Ok((None, greeting_source(conversation, character, budget)?))
}

/// The selected greeting belongs to the original conversation even when a start trigger has replaced its rows.
pub(crate) fn repeat_back_source(conversation: &Value, character: &Value, adopted: Option<&Value>, chat_index: i64, budget: &Budget)
    -> Result<(Option<usize>, HostReply), StageError> {
    let rows = messages(adopted.unwrap_or(conversation), budget)?;
    // TS reads the target's role only inside the walk. A buffered first pass has no target yet.
    if chat_index <= 0 { return Ok((None, greeting_source(conversation, character, budget)?)); }
    let index = chat_index as usize;
    let Some(target) = rows.get(index).filter(|row| !nullish(Some(*row))) else {
        return Ok((None, HostReply::Failed { message: Text::from_str(MISSING_ROLE, budget)? }));
    };
    let role = property(target, "role", budget)?.unwrap_or(&Value::Undefined);
    previous_source(conversation, character, &rows[..index], role, budget)
}

fn previous_source(conversation: &Value, character: &Value, earlier: &[Value], target_role: &Value, budget: &Budget)
    -> Result<(Option<usize>, HostReply), StageError> {
    for (index, current) in earlier.iter().enumerate().rev() {
        budget.work(1)?;
        if nullish(Some(current)) { return Ok((None, HostReply::Failed { message: Text::from_str(MISSING_ROLE, budget)? })); }
        let current_role = property(current, "role", budget)?.unwrap_or(&Value::Undefined);
        if strict_equals(current_role, target_role) {
            return Ok((Some(index), repeat_back_text(property(current, "data", budget)?, budget)?));
        }
    }
    Ok((None, greeting_source(conversation, character, budget)?))
}

fn greeting_source(conversation: &Value, character: &Value, budget: &Budget) -> Result<HostReply, StageError> {
    let conversation = risunest_records::conversation::Conversation::new(conversation)?;
    let character = risunest_records::character::Character::new(character)?;
    Ok(HostReply::Value(Value::Text(crate::history::greeting_source(character, conversation, budget)?)))
}

fn repeat_back_text(value: Option<&Value>, budget: &Budget) -> Result<HostReply, StageError> {
    Ok(HostReply::Value(Value::Text(stored_text(value, budget)?)))
}

pub(super) fn stored_text(value: Option<&Value>, budget: &Budget) -> Result<Text, StageError> {
    Ok(value.unwrap_or(&Value::Undefined).stored_text(budget)?
        .map_or_else(|| Text::from_str("", budget), Ok)?)
}

/// Where an edit that moves messages leaves the one at `index`, or `None` when it removes it. A replacement keeps the
/// first message with its id.
pub(super) fn moved_index(edit: &MessageEdit, index: usize, id: Option<&Text>, history_start: usize, length: usize, budget: &Budget)
    -> Result<Option<usize>, StageError> {
    Ok(match edit {
        MessageEdit::Cut { start, end } => {
            let range = window_slice(*start, *end, history_start, length);
            range.contains(&index).then(|| index - range.start)
        }
        MessageEdit::Remove { index: at } => match window_splice_index(*at, history_start, length) {
            Some(at) if at == index => None,
            Some(at) if at < index => Some(index - 1),
            _ => Some(index),
        },
        MessageEdit::Insert { index: at, .. } =>
            Some(index + usize::from(window_splice_index(*at, history_start, length).is_some_and(|at| at <= index))),
        MessageEdit::Replace { messages } => {
            let Some(id) = id else { return Ok(None) };
            for (at, message) in messages.array().unwrap_or_default().iter().enumerate() {
                if message_id(message, budget)?.is_some_and(|stored| stored.equals(id)) { return Ok(Some(at)); }
            }
            None
        }
        _ => Some(index),
    })
}

/// The message count after an edit, by the index rules of `edit_window_messages`.
pub(super) fn length_after(edit: &MessageEdit, history_start: usize, length: usize) -> usize {
    match edit {
        MessageEdit::Cut { start, end } => window_slice(*start, *end, history_start, length).len(),
        MessageEdit::Remove { index } => length - usize::from(window_splice_index(*index, history_start, length).is_some_and(|at| at < length)),
        MessageEdit::Append { .. } => length + 1,
        MessageEdit::Insert { index, .. } => length + usize::from(window_splice_index(*index, history_start, length).is_some()),
        MessageEdit::Replace { messages } => messages.array().map_or(0, <[Value]>::len),
        _ => length,
    }
}

/// Whether an edit can move the messages after it.
pub(super) fn moves_messages(effect: &Effect) -> bool {
    matches!(effect, Effect::Message(MessageEdit::Cut { .. } | MessageEdit::Remove { .. } | MessageEdit::Insert { .. }
        | MessageEdit::Replace { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_back_reads_a_stored_greeting_or_empty_text() {
        let budget = crate::machine::tests::budget();
        let chat = risunest_ir::parse_json(r#"{"fmIndex":"1","message":[{"role":"char","data":"current"}]}"#, &budget).unwrap();
        let character = risunest_ir::parse_json(r#"{"alternateGreetings":["first",27]}"#, &budget).unwrap();
        let (_, reply) = repeat_back_source(&chat, &character, None, 0, &budget).unwrap();
        assert!(matches!(reply, HostReply::Value(Value::Text(text)) if text.equals_ascii(b"27")));

        let character = risunest_ir::parse_json(r#"{"alternateGreetings":{"1":"not an alternate"}}"#, &budget).unwrap();
        let (_, reply) = repeat_back_source(&chat, &character, None, 0, &budget).unwrap();
        assert!(matches!(reply, HostReply::Value(Value::Text(text)) if text.len_units() == 0));
    }

    /// The `precomputedResponseVariants` rows of `benchmarks/rust-core-oracles/response.oracle.test.ts`. The stage's
    /// output message always has the generation id as its `chatId`, so stored messages reach the group id only here.
    #[test]
    fn response_variants_match_the_typescript_rows() {
        use sha2::Digest;
        const CASES: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/response/variants.cases.json");
        const EXPECTED: &str = include_str!("../../../../../tests/fixtures/rust-core/response/variants.expected.json");
        let budget = crate::machine::tests::budget();
        let get = |value: &Value, key: &str| -> Option<Value> {
            value.get(key.as_bytes(), &budget).unwrap().map(|value| copy(value, &budget).unwrap())
        };
        let string = |text: &Text| String::from_utf16_lossy(&text.units().collect::<Vec<_>>());
        let json = |value: &Value| risunest_ir::json::stringify(value, &budget).unwrap().map(|text| string(&text)).unwrap_or_default();
        let expected = risunest_ir::parse_json(EXPECTED, &budget).unwrap();
        let digest: String = sha2::Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(matches!(get(&expected, "fixtureSha256"), Some(Value::Text(sha)) if string(&sha) == digest), "recorded from other cases");
        let cases = risunest_ir::parse_json(std::str::from_utf8(CASES).unwrap(), &budget).unwrap();
        let (cases, rows) = (get(&cases, "cases").unwrap(), get(&expected, "cases").unwrap());
        let (cases, rows) = (cases.array().unwrap(), rows.array().unwrap());
        assert_eq!(cases.len(), rows.len());
        let mut thrown = 0;
        for (case, row) in cases.iter().zip(rows) {
            let id = json(&get(case, "id").unwrap());
            assert_eq!(id, json(&get(row, "id").unwrap()));
            let values: Vec<Text> = get(case, "values").unwrap().array().unwrap().iter().map(|value| value.to_text(&budget).unwrap()).collect();
            let result = get(row, "result").unwrap();
            match (with_variants(&get(case, "message").unwrap(), &values, &budget), get(&result, "result"), get(&result, "error")) {
                (Ok(stored), Some(expected), None) => assert_eq!(json(&stored), json(&expected), "{id}"),
                (Err(StageError::Invalid(name)), None, Some(Value::Text(error))) if name == "responseVariants.groupId" => {
                    assert!(string(&error).starts_with("TypeError"), "{id}");
                    thrown += 1;
                }
                (result, expected, error) => panic!("{id}: {result:?} for {expected:?}, {error:?}"),
            }
        }
        assert_eq!(thrown, 1);
    }
}
