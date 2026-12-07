use super::inputs::{PreparationError, PreparationSnapshot};
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{Effect, MessageEdit};
use risunest_ir::{Budget, Text, Value as Ir};
use risunest_records::edits::{window_at_index, window_slice, window_splice_index};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{atomic::AtomicBool, Arc};

/// The author note a send writes with its chat variables, and the stored note it read (`None` when absent).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedNote {
    pub value: Value,
    pub original: Option<Value>,
}

/// The stored history rows the start trigger's message edits change: `rows` replace `delete_count` rows at `start` of
/// the `base_count` rows the preparation read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedMessages {
    pub base_count: usize,
    pub start: usize,
    pub delete_count: usize,
    pub rows: Vec<Value>,
}

impl PreparedMessages {
    /// The history's row count once the edits are stored.
    pub(crate) fn count(&self) -> usize { self.base_count - self.delete_count + self.rows.len() }
}

/// The memory field preparation writes, including removal for `undefined`, and the value it read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedMemory {
    pub value: Option<Value>,
    pub original: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PreparedVariablePlan {
    /// Chat-variable writes in effect order; a later write of the same name keeps the last value. An `undefined` write
    /// holds its place as null.
    pub assignments: Vec<(String, Value)>,
    /// The names whose last write is `undefined`, which the stored variables leave out.
    pub removed: BTreeSet<String>,
    pub original: BTreeMap<String, Option<Value>>,
    /// The malformed container this preparation read, when a variable write needs to replace it.
    pub malformed_scriptstate: Option<Value>,
    pub note: Option<PreparedNote>,
    pub last_memory: Option<PreparedMemory>,
    pub supa_memory_data: Option<PreparedMemory>,
    pub hypa_v2_data: Option<PreparedMemory>,
    pub hypa_v3_data: Option<PreparedMemory>,
    /// The message edits, which TS stores with the variables (`ScriptConversationAccess.commit`).
    pub messages: Option<PreparedMessages>,
    /// Canonical GUI selection, independent of the effective send preset override.
    pub selected_preset_id: Option<String>,
}

impl PreparedVariablePlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.assignments.is_empty() && self.note.is_none() && self.last_memory.is_none()
            && self.supa_memory_data.is_none() && self.hypa_v2_data.is_none() && self.hypa_v3_data.is_none()
            && self.messages.is_none()
    }
}

fn string(text: &Text) -> Option<String> { String::from_utf16(&text.units().collect::<Vec<_>>()).ok() }

// Text as TS's next native save writes it: each isolated surrogate becomes one U+FFFD (`prepareNativePersistenceValue`).
pub(super) fn saved_text(text: &Text) -> String {
    text.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&text.units().collect::<Vec<_>>()))
}

// The JSON TS holds for a chat variable after its next save and reload, as `JSON.stringify` writes it: -0 is 0, a
// non-finite number is null, an `undefined` member is left out of an object and is null in an array, and text and keys
// are `saved_text`. Of two keys that become the same, the later value is kept. `None` is `undefined`, which removes the
// variable.
pub(super) fn stored(value: &Ir) -> Option<Value> {
    Some(match value {
        Ir::Undefined => return None,
        Ir::Null => Value::Null,
        Ir::Bool(value) => Value::Bool(*value),
        Ir::Number(number) if number.is_finite() => {
            let number = if *number == 0.0 { 0.0 } else { *number };
            // The number as JSON text reads it, which an integer keeps as an integer.
            serde_json::from_str(ryu_js::Buffer::new().format_finite(number)).unwrap_or(Value::Null)
        }
        Ir::Number(_) => Value::Null,
        Ir::Text(text) => Value::String(saved_text(text)),
        Ir::Array(items) => Value::Array(items.as_slice().iter().map(|item| stored(item).unwrap_or(Value::Null)).collect()),
        Ir::Object(entries) => {
            let mut object = Map::new();
            for (key, item) in entries.as_slice() {
                if let Some(item) = stored(item) { object.insert(saved_text(key), item); }
            }
            Value::Object(object)
        }
    })
}

// Whether TS's next save stores a value as it is: null, a boolean, a finite number or well-formed text. TS reads any other
// value as it was written until that save.
fn as_is(value: &Ir) -> bool {
    match value {
        Ir::Null | Ir::Bool(_) => true,
        Ir::Number(number) => number.is_finite(),
        Ir::Text(text) => string(text).is_some(),
        _ => false,
    }
}

// The stored array `setFullChatMain` assigns, as `JSON.stringify` writes it; a row that is not an object with text data
// declines.
fn replaced(messages: &Ir) -> Option<Vec<Value>> {
    let budget = Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).ok()?;
    let text = risunest_ir::json::stringify(messages, &budget).ok()??;
    let rows: Vec<Value> = serde_json::from_str(&string(&text)?).ok()?;
    rows.iter().all(|row| row["data"].is_string()).then_some(rows)
}

fn role_name(role: &MessageRole) -> &'static str { match role { MessageRole::User => "user", MessageRole::Char => "char" } }

// One trigger or Lua edit of the stored rows under the index rules of `risunest_records::edits::edit_messages`, which the
// prompt reads the same edits through. Message data is text; other values decline for now.
fn edit_rows(rows: &mut Vec<Value>, offset: usize, edit: &MessageEdit) -> Result<(), PreparationError> {
    let declined = || PreparationError::Invalid("effect.message".into());
    let text = |data: &Ir| match data { Ir::Text(text) => string(text).map(Value::String), _ => None }.ok_or_else(declined);
    match edit {
        MessageEdit::SetData { index, data } => {
            if let Some(row) = window_at_index(*index, offset, rows.len()).and_then(|at| rows[at].as_object_mut()) {
                row.insert("data".into(), text(data)?);
            }
        }
        MessageEdit::Cut { start, end } => {
            let range = window_slice(*start, *end, offset, rows.len());
            rows.truncate(range.end);
            rows.drain(..range.start);
        }
        MessageEdit::SetRole { index, role } => {
            if let Some(row) = window_at_index(*index, offset, rows.len()).and_then(|at| rows[at].as_object_mut()) {
                row.insert("role".into(), role_name(role).into());
            }
        }
        MessageEdit::Remove { index } => {
            let Some(at) = window_splice_index(*index, offset, rows.len()) else { return Ok(()); };
            if at < rows.len() { rows.remove(at); }
        }
        MessageEdit::Append { role, data, chat_id } => {
            rows.push(json!({ "role": role_name(role), "data": text(data)?, "chatId": string(chat_id).ok_or_else(declined)? }));
        }
        MessageEdit::Insert { index, role, data, chat_id } => {
            let Some(at) = window_splice_index(*index, offset, rows.len()) else { return Ok(()); };
            rows.insert(at, json!({ "role": role_name(role), "data": text(data)?, "chatId": string(chat_id).ok_or_else(declined)? }));
        }
        MessageEdit::Replace { messages } => *rows = replaced(messages).ok_or_else(declined)?,
        _ => return Err(PreparationError::Invalid("effect".into())),
    }
    Ok(())
}

// The edited rows as one range of the stored ones: the rows between the unchanged prefix and suffix.
fn replacement(stored: &[Value], rows: &[Value], offset: usize) -> Option<PreparedMessages> {
    let start = stored.iter().zip(rows).take_while(|(stored, row)| stored == row).count();
    let end = stored[start..].iter().rev().zip(rows[start..].iter().rev()).take_while(|(stored, row)| stored == row).count();
    if start == stored.len() && start == rows.len() { return None; }
    Some(PreparedMessages { base_count: offset + stored.len(), start: offset + start, delete_count: stored.len() - start - end,
        rows: rows[start..rows.len() - end].to_vec() })
}

// Retain the representable prefix if a later completed effect cannot be stored by this route. A chat variable whose name
// or value TS's next save would change (`as_is`) is one: a trigger or CBS write of one declines.
pub(crate) fn preparation_variables(snapshot: &PreparationSnapshot, effects: &[Effect])
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    converted(snapshot, effects, false)
}

/// `preparation_variables` for a run whose Lua thread ran a call: every chat variable is stored as TS's next save stores
/// it (`stored`), since a Lua write can hold any value.
pub(crate) fn lua_preparation_variables(snapshot: &PreparationSnapshot, effects: &[Effect])
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    converted(snapshot, effects, true)
}

fn converted(snapshot: &PreparationSnapshot, effects: &[Effect], saved: bool) -> (PreparedVariablePlan, Result<(), PreparationError>) {
    let mut plan = PreparedVariablePlan::default();
    let mut edited: Option<Vec<Value>> = None;
    let scriptstate = snapshot.history.conversation.get("scriptstate");
    let state = scriptstate.and_then(Value::as_object);
    let convert = |plan: &mut PreparedVariablePlan, edited: &mut Option<Vec<Value>>| -> Result<(), PreparationError> {
        for effect in effects {
            match effect {
                Effect::ChatVariable { name, value } => {
                    if !saved && string(name).is_none() { return Err(PreparationError::Invalid("effect.variable.name".into())); }
                    if !saved && !as_is(value) { return Err(PreparationError::Invalid("effect.variable.value".into())); }
                    let name = saved_text(name);
                    let value = stored(value);
                    if plan.assignments.is_empty() && state.is_none() {
                        plan.malformed_scriptstate = scriptstate.filter(|state| !state.is_null()).cloned();
                    }
                    let key = format!("${name}");
                    plan.original.entry(key.clone()).or_insert_with(|| state.and_then(|state| state.get(&key)).cloned());
                    plan.selected_preset_id = snapshot.selected_preset_id.clone();
                    match value {
                        Some(value) => { plan.removed.remove(&name); plan.assignments.push((name, value)); }
                        None => { plan.removed.insert(name.clone()); plan.assignments.push((name, Value::Null)); }
                    }
                }
                Effect::ChatField { field, value } if field.equals_ascii(b"note") => {
                    // The author note is text.
                    let value = match value { Ir::Text(text) => string(text).map(Value::String), _ => None }
                        .ok_or_else(|| PreparationError::Invalid("effect.note".into()))?;
                    let original = match plan.note.take() {
                        Some(note) => note.original,
                        None => snapshot.history.conversation.get("note").cloned(),
                    };
                    plan.selected_preset_id = snapshot.selected_preset_id.clone();
                    plan.note = Some(PreparedNote { value, original });
                }
                Effect::Message(edit) => {
                    // An edit that declines leaves the rows as they were.
                    edit_rows(edited.get_or_insert_with(|| snapshot.history.messages.clone()), snapshot.history.offset(), edit)?;
                    plan.selected_preset_id = snapshot.selected_preset_id.clone();
                }
                Effect::ChatField { field, value } => {
                    let (field, write) = match field.as_unicode() {
                        Some("lastMemory") => ("lastMemory", &mut plan.last_memory),
                        Some("supaMemoryData") => ("supaMemoryData", &mut plan.supa_memory_data),
                        Some("hypaV2Data") => ("hypaV2Data", &mut plan.hypa_v2_data),
                        Some("hypaV3Data") => ("hypaV3Data", &mut plan.hypa_v3_data),
                        _ => return Err(PreparationError::Invalid("effect".into())),
                    };
                    let original = match write.take() {
                        Some(memory) => memory.original,
                        None => snapshot.history.conversation.get(field).cloned(),
                    };
                    plan.selected_preset_id = snapshot.selected_preset_id.clone();
                    *write = Some(PreparedMemory { value: stored(value), original });
                }
                _ => return Err(PreparationError::Invalid("effect".into())),
            }
        }
        Ok(())
    };
    let mut result = convert(&mut plan, &mut edited);
    // A history the store cannot read back whole declines, as one too large to reserve does.
    if let Some(rows) = edited {
        if crate::persistent_store::generation::generation_history_fits(&rows) {
            plan.messages = replacement(&snapshot.history.messages, &rows, snapshot.history.offset());
        } else if result.is_ok() {
            result = Err(PreparationError::Invalid("effect.message".into()));
        }
    }
    (plan, result)
}

pub(crate) fn buffered_response_variables(snapshot: &PreparationSnapshot, effects: Vec<risunest_prompt::response::ResponseEffect>)
    -> Result<PreparedVariablePlan, PreparationError>
{
    use risunest_prompt::response::ResponseEffect;
    let mut variables = Vec::new();
    let mut edited = None;
    let stored = &snapshot.history.messages;
    for effect in effects {
        match effect {
            ResponseEffect::Conversation(effect @ Effect::ChatVariable { .. }) => variables.push(effect),
            ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index, data: Ir::Text(data) })) => {
                // The reply is taken from the stage's final row. The earlier stored rows keep their existing fields.
                let output = snapshot.history.total() as f64 - usize::from(snapshot.mode.is_continue()) as f64;
                if index == output { continue; }
                let index = window_at_index(index, snapshot.history.offset(), stored.len()).ok_or_else(|| PreparationError::Invalid("effect.message".into()))?;
                let rows = edited.get_or_insert_with(|| stored.clone());
                let row = rows[index].as_object_mut().ok_or_else(|| PreparationError::Invalid("effect.message".into()))?;
                row.insert("data".into(), Value::String(saved_text(&data)));
            }
            ResponseEffect::AppendMessage(_) | ResponseEffect::SetMessage { .. } | ResponseEffect::Emotion(_) => {}
            ResponseEffect::Conversation(_) => return Err(PreparationError::Invalid("effect".into())),
        }
    }
    let (mut plan, result) = converted(snapshot, &variables, true);
    result?;
    if let Some(rows) = edited {
        let start = stored.iter().zip(&rows).take_while(|(previous, current)| previous == current).count();
        if start < stored.len() {
            plan.messages = Some(PreparedMessages { base_count: snapshot.history.total(), start: snapshot.history.offset() + start,
                delete_count: stored.len() - start, rows: rows.into_iter().skip(start).collect() });
        }
    }
    Ok(plan)
}

/// Admission's dry run of the same conversion: an effect this route cannot store declines as `effect`, so TS runs the
/// send instead. The probe runs no Lua, so every chat variable here is a trigger or CBS write.
pub(crate) fn preparation_plan(snapshot: &PreparationSnapshot, effects: &[Effect])
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    let (plan, result) = preparation_variables(snapshot, effects);
    (plan, result.map_err(|_| PreparationError::Unsupported("effect".into())))
}
