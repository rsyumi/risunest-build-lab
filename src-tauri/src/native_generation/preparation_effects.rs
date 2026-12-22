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

/// A stored field outside the conversation's own that a trigger or Lua write of the send changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordUnit {
    /// A field of the send's character, one of [`CHARACTER_RECORD_FIELDS`].
    Character(&'static str),
    /// The prompt of the persona the root selects, by that persona's ID; TS's next save stores the root `personaPrompt`
    /// there.
    Persona(String),
    /// The send's conversation's `localLore`.
    LocalLore,
}

/// The character fields a trigger (`globalLore`, `desc`, `replaceGlobalNote`) or Lua (`name`, `desc`, `firstMessage`,
/// `backgroundHTML`) write stores.
pub(crate) const CHARACTER_RECORD_FIELDS: [&str; 6] = ["globalLore", "desc", "replaceGlobalNote", "name", "firstMessage", "backgroundHTML"];

impl RecordUnit {
    /// The unit for a write of `field`, with `persona` the ID of the persona the root selects.
    pub(crate) fn of(field: &str, persona: Option<&str>) -> Option<Self> {
        match field {
            "personaPrompt" => persona.map(|id| Self::Persona(id.to_owned())),
            "localLore" => Some(Self::LocalLore),
            field => CHARACTER_RECORD_FIELDS.iter().find(|name| **name == field).map(|name| Self::Character(name)),
        }
    }
}

/// A record write as TS's next save stores it (`None` removes the field) and the value preparation read (`None` when
/// absent).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedRecord {
    pub unit: RecordUnit,
    pub value: Option<Value>,
    pub original: Option<Value>,
}

/// The ID of the persona the root selects, which a `v2SetPersonaDesc` write changes.
pub(super) fn selected_persona_id<'a>(root: &'a Value, conversation: &Value) -> Option<&'a str> {
    super::inputs::selected_persona(root, conversation).0.and_then(|persona| persona["id"].as_str())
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
    /// The record writes in the order each unit was first written; a later write of a unit keeps the last value and the
    /// first original.
    pub records: Vec<PreparedRecord>,
}

impl PreparedVariablePlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.assignments.is_empty() && self.note.is_none() && self.last_memory.is_none()
            && self.supa_memory_data.is_none() && self.hypa_v2_data.is_none() && self.hypa_v3_data.is_none()
            && self.messages.is_none() && self.records.is_empty()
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

// Retain the representable prefix if a later completed effect cannot be stored by this route. Every chat variable is
// stored as TS's next save stores it (`stored`), whether a trigger, CBS, lore or Lua wrote it.
pub(crate) fn preparation_variables(snapshot: &PreparationSnapshot, effects: &[Effect])
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    converted(snapshot, effects)
}

fn converted(snapshot: &PreparationSnapshot, effects: &[Effect]) -> (PreparedVariablePlan, Result<(), PreparationError>) {
    let mut plan = PreparedVariablePlan::default();
    let mut edited: Option<Vec<Value>> = None;
    let scriptstate = snapshot.history.conversation.get("scriptstate");
    let state = scriptstate.and_then(Value::as_object);
    let persona = selected_persona_id(&snapshot.root, &snapshot.history.conversation);
    let record = |plan: &mut PreparedVariablePlan, unit: Option<RecordUnit>, value: Option<Value>| -> Result<(), PreparationError> {
        let reserved = |unit: &RecordUnit| snapshot.record_units.as_ref().map_or(true, |units| units.contains(unit));
        // A persona selected after the reservation named another one keeps its prompt, as a unit another writer changed
        // keeps its value.
        if let Some(unit @ RecordUnit::Persona(_)) = &unit {
            let persona = |unit: &RecordUnit| matches!(unit, RecordUnit::Persona(_));
            if !reserved(unit) && snapshot.record_units.as_ref().is_some_and(|units| units.iter().any(persona)) { return Ok(()); }
        }
        // A write of a unit the reservation's guard does not hold declines.
        let unit = unit.filter(reserved).ok_or_else(|| PreparationError::Invalid("effect.record".into()))?;
        plan.selected_preset_id = snapshot.selected_preset_id.clone();
        if let Some(record) = plan.records.iter_mut().find(|record| record.unit == unit) {
            record.value = value;
            return Ok(());
        }
        let original = match &unit {
            RecordUnit::Character(field) => snapshot.history.character.get(*field),
            RecordUnit::Persona(_) => super::inputs::selected_persona(&snapshot.root, &snapshot.history.conversation).0
                .and_then(|persona| persona.get("personaPrompt")),
            RecordUnit::LocalLore => snapshot.history.conversation.get("localLore"),
        };
        plan.records.push(PreparedRecord { unit, value, original: original.cloned() });
        Ok(())
    };
    let convert = |plan: &mut PreparedVariablePlan, edited: &mut Option<Vec<Value>>| -> Result<(), PreparationError> {
        for effect in effects {
            match effect {
                Effect::CharacterValue { field, value } => {
                    let field = field.as_unicode().filter(|field| matches!(*field, "globalLore" | "desc" | "replaceGlobalNote"))
                        .ok_or_else(|| PreparationError::Invalid("effect".into()))?;
                    record(plan, RecordUnit::of(field, None), stored(value))?;
                }
                Effect::CharacterField { field, value } => {
                    let field = field.as_unicode().filter(|field| matches!(*field, "name" | "desc" | "firstMessage" | "backgroundHTML"))
                        .ok_or_else(|| PreparationError::Invalid("effect".into()))?;
                    record(plan, RecordUnit::of(field, None), Some(Value::String(saved_text(value))))?;
                }
                Effect::PersonaPrompt { value } => record(plan, RecordUnit::of("personaPrompt", persona), stored(value))?,
                Effect::ChatField { field, value } if field.equals_ascii(b"localLore") =>
                    record(plan, Some(RecordUnit::LocalLore), stored(value))?,
                Effect::ChatVariable { name, value } => {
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
    let (mut plan, result) = converted(snapshot, &variables);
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
