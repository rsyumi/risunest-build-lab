use super::{inputs::{PreparationError, PreparationSnapshot}, root_defaults};
use crate::persistent_store::generation::{move_partial_row, GenerationScriptVariables};
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{Effect, MessageEdit};
use risunest_ir::{Budget, Text, Value as Ir};
use risunest_prompt::response::ResponseEffect;
use risunest_records::edits::{window_at_index, window_slice, window_splice_index};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::Range;
use std::sync::{atomic::AtomicBool, Arc};

/// The author note a send writes with its chat variables, and the stored note it read (`None` when absent).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedNote {
    pub value: Value,
    pub original: Option<Value>,
}

/// Disjoint changes in increasing order of their positions before the edits.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedMessages {
    pub base_count: usize,
    pub ranges: Vec<PreparedRange>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedRange {
    pub start: usize,
    pub base: Vec<Value>,
    pub rows: Vec<Value>,
    /// The `base` row each of `rows` was. `None` for an added one.
    pub origins: Vec<Option<usize>>,
    /// The ID of the row before them.
    pub before: Option<String>,
    /// Fallback predecessors if another writer deleted the preceding row.
    pub anchors: Vec<String>,
}

impl PreparedMessages {
    /// The history's row count once the edits are stored.
    pub(crate) fn count(&self) -> usize {
        self.ranges.iter().fold(self.base_count, |count, range| count - range.base.len() + range.rows.len())
    }
}

/// A row of the range an output trigger's message edits leave.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EditedRow {
    /// A row stored whole. `base` counts the replaced rows, for one that takes the place of a row.
    New { row: Value, base: Option<usize> },
    /// The row stored at this absolute index, with these fields set over it.
    Stored { index: usize, changes: Map<String, Value> },
    Reply,
}

/// The rows with the IDs `base` at the original position `start` become `rows`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReplyRange {
    pub start: usize,
    pub base: Vec<Option<String>>,
    /// The ID of the row before them.
    pub before: Option<String>,
    pub anchors: Vec<String>,
    pub rows: Vec<EditedRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReplyEdits {
    pub base_count: usize,
    pub ranges: Vec<ReplyRange>,
    /// Where the edits leave the reply, or the last message when the reply has no choices. `None` when they removed it.
    pub reply: Option<usize>,
    pub reply_role: Option<Value>,
    /// How many messages a new reply had between it and the question of a reroll, once its listeners had moved theirs.
    pub ahead: Option<usize>,
}

/// The memory field preparation writes, including removal for `undefined`, and the value it read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedMemory {
    pub value: Option<Value>,
    pub original: Option<Value>,
}

/// A stored field outside the conversation's own that a trigger or Lua write of the send changes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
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

    /// The stored `value` as a script reads it: a lorebook with the texts that its entries lack.
    pub(crate) fn loaded(&self, value: Option<Value>) -> Option<Value> {
        if matches!(self, Self::LocalLore | Self::Character("globalLore")) { value.map(root_defaults::record_lorebook) } else { value }
    }
}

/// A record write as TS's next save stores it (`None` removes the field) and the value the stage read (`None` when
/// absent).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedRecord {
    pub unit: RecordUnit,
    pub value: Option<Value>,
    pub original: Option<Value>,
}

impl PreparedRecord {
    /// Whether the stored `current` is what the script's write started from.
    pub(crate) fn holds_original(&self, current: Option<&Value>) -> bool {
        current == self.original.as_ref() || self.unit.loaded(current.cloned()) == self.unit.loaded(self.original.clone())
    }
}

/// `record` over the value that is stored now. A value the run has not read stays, and the lorebook takes the entries the
/// run put into the one it read.
pub(crate) fn settled(record: &PreparedRecord, current: Option<Value>) -> Option<PreparedRecord> {
    let value = match &record.unit {
        RecordUnit::LocalLore => {
            fn entries(lore: Option<&Value>) -> &[Value] { lore.and_then(Value::as_array).map_or(&[], Vec::as_slice) }
            let (mut before, written) = (entries(record.original.as_ref()).iter(), entries(record.value.as_ref()));
            let kept = written.iter().take_while(|entry| before.any(|held| held == *entry)).count();
            let stored = record.unit.loaded(current.clone());
            let mut lore = entries(stored.as_ref()).to_vec();
            for entry in &written[kept..] { crate::native_script::put_lore(&mut lore, entry.clone()); }
            Some(Value::Array(lore))
        }
        _ if record.holds_original(current.as_ref()) => record.value.clone(),
        _ => return None,
    };
    Some(PreparedRecord { unit: record.unit.clone(), value, original: current })
}

/// The ID of the persona the root selects, which a `v2SetPersonaDesc` write changes.
pub(crate) fn selected_persona_id<'a>(root: &'a Value, conversation: &Value) -> Option<&'a str> {
    super::inputs::selected_persona(root, conversation).0.and_then(|persona| persona["id"].as_str())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PreparedVariablePlan {
    /// Chat-variable writes in effect order; a later write of the same name keeps the last value. An `undefined` write
    /// holds its place as null.
    pub assignments: Vec<(String, Value)>,
    /// The names whose last write is `undefined`, which the stored variables leave out.
    pub removed: BTreeSet<String>,
    /// When the send wrote a variable, in milliseconds. A name without a time was just written.
    pub written_at: BTreeMap<String, u64>,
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
    /// The message edits an output trigger adds to the stored reply, never together with `messages`.
    pub reply_edits: Option<ReplyEdits>,
    /// Image keys returned to scripts during preparation, checked only against edited messages.
    pub prepared_inlays: Vec<String>,
    /// Absolute indices of acknowledged plugin edits in this response's replacement range.
    pub patched_rows: Vec<usize>,
    /// Canonical GUI selection, independent of the effective send preset override.
    pub selected_preset_id: Option<String>,
    /// The record writes in the order each unit was first written; a later write of a unit keeps the last value and the
    /// first original.
    pub records: Vec<PreparedRecord>,
}

impl PreparedVariablePlan {
    pub(super) fn character_name_write(&self) -> Option<&str> {
        self.records.iter().find(|record| record.unit == RecordUnit::Character("name"))?.value.as_ref()?.as_str()
    }

    /// Notes when each variable was last written. `made` counts the effects there were at a time the send waited, and the
    /// later ones were just made.
    pub(super) fn note_times(&mut self, effects: &[Effect], made: &[(usize, u64)]) {
        let now = now_ms();
        for (index, effect) in effects.iter().enumerate() {
            let Effect::ChatVariable { name, .. } = effect else { continue };
            self.written_at.insert(saved_text(name), made.iter().find(|(count, _)| *count > index).map_or(now, |(_, time)| *time));
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.assignments.is_empty() && self.note.is_none() && self.last_memory.is_none()
            && self.supa_memory_data.is_none() && self.hypa_v2_data.is_none() && self.hypa_v3_data.is_none()
            && self.messages.is_none() && self.reply_edits.is_none() && self.records.is_empty()
    }
}

/// The wall clock that also stamps the store's writes. Without one a variable counts as the older write.
pub(super) fn now_ms() -> u64 {
    crate::persistent_store::device_store::now_ms().ok().and_then(|now| now.try_into().ok()).unwrap_or(0)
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

// One preparation edit of the stored rows under the index rules of `risunest_records::edits::edit_messages`, which the
// prompt reads the same edits through. Message data is text; other values decline for now.
pub(super) fn edit_rows(rows: &mut Vec<Value>, offset: usize, edit: &MessageEdit) -> Result<(), PreparationError> {
    let declined = || PreparationError::Invalid("effect.message".into());
    let text = |data: &Ir| match data { Ir::Text(text) => string(text).map(Value::String), _ => None }.ok_or_else(declined);
    match edit {
        MessageEdit::SetData { index, data } => {
            if let Some(row) = window_at_index(*index, offset, rows.len()).and_then(|at| rows[at].as_object_mut()) {
                row.insert("data".into(), text(data)?);
            }
        }
        MessageEdit::SetId { index, chat_id } => {
            let at = window_at_index(*index, offset, rows.len()).ok_or_else(declined)?;
            if !super::operation::history_id_vacant(&rows[at], true) { return Err(declined()); }
            let row = rows[at].as_object_mut().ok_or_else(declined)?;
            row.insert("chatId".into(), Value::String(string(chat_id).ok_or_else(declined)?));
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

fn row_id(row: &Value) -> Option<String> { row["chatId"].as_str().map(str::to_owned) }

/// What a message of a replaced list is found by.
#[derive(Clone, Copy)]
struct RowKey<'a> { id: Option<&'a str>, role: Option<&'a str>, data: Option<&'a str> }

impl<'a> RowKey<'a> {
    fn of(field: impl Fn(&str) -> Option<&'a Value>) -> Self {
        let text = |name| field(name).and_then(Value::as_str);
        Self { id: text("chatId").filter(|id| !id.is_empty()), role: text("role"), data: text("data") }
    }
}

fn row_keys(rows: &[Value]) -> Vec<RowKey<'_>> { rows.iter().map(|row| RowKey::of(|name| row.get(name))).collect() }

// Where each message of a replaced list was. Such a list gives every message an ID, so one that had none is found by its
// role and text, or by its place in a list of the same length.
fn list_origins(before: &[RowKey<'_>], rows: &[RowKey<'_>]) -> Vec<Option<usize>> {
    let (mut ids, mut texts) = (HashMap::<_, VecDeque<usize>>::new(), HashMap::<_, VecDeque<usize>>::new());
    for (index, row) in before.iter().enumerate() {
        match row.id {
            Some(id) => ids.entry(id).or_default().push_back(index),
            None => texts.entry((row.role, row.data)).or_default().push_back(index),
        }
    }
    let mut origins: Vec<_> = rows.iter().map(|row| match row.id.and_then(|id| ids.get_mut(id)) {
        Some(found) => found.pop_front(),
        None => texts.get_mut(&(row.role, row.data)).and_then(VecDeque::pop_front),
    }).collect();
    if before.len() == rows.len() {
        for at in texts.into_values().flatten() { origins[at] = origins[at].or(Some(at)); }
    }
    origins
}

/// The stored rows under a preparation's edits, and the stored row each one was.
struct Edited { rows: Vec<Value>, origins: Vec<Option<usize>> }

fn edit_origins(origins: &mut Vec<Option<usize>>, offset: usize, edit: &MessageEdit) {
    match edit {
        MessageEdit::Cut { start, end } => {
            let range = window_slice(*start, *end, offset, origins.len());
            origins.truncate(range.end);
            origins.drain(..range.start);
        }
        MessageEdit::Remove { index } => {
            if let Some(at) = window_splice_index(*index, offset, origins.len()).filter(|at| *at < origins.len()) { origins.remove(at); }
        }
        MessageEdit::Append { .. } => origins.push(None),
        MessageEdit::Insert { index, .. } => {
            if let Some(at) = window_splice_index(*index, offset, origins.len()) { origins.insert(at, None); }
        }
        _ => {}
    }
}

fn invalid_message() -> PreparationError { PreparationError::Invalid("effect.message".into()) }

fn history_error(error: risunest_ir::stage::StageError) -> PreparationError {
    match error {
        risunest_ir::stage::StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
        risunest_ir::stage::StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
        _ => invalid_message(),
    }
}

// Only a whole-list replacement needs the correspondence of every row. Other edits
// keep their untouched runs in History until the owned store plan is extracted.
struct PagedEdits {
    history: risunest_records::history::History,
    replaced_origins: Option<Vec<Option<usize>>>,
}

impl PagedEdits {
    fn apply(&mut self, edit: &MessageEdit, b: &Budget) -> Result<(), PreparationError> {
        use risunest_ir::history::{HistorySource, Projection::Field};
        let history = &mut self.history;
        let floor = history.floor();
        let len = history.len() - floor;
        let text = |data: &Ir| matches!(data, Ir::Text(text) if string(text).is_some());
        let mut replacement = None;
        match edit {
            MessageEdit::SetId { index, chat_id } => {
                let at = window_at_index(*index, floor, len).ok_or_else(invalid_message)?;
                let id = history.row(floor + at, Field("chatId"), b).map_err(history_error)?;
                if !history.is_record(floor + at, b).map_err(history_error)?
                    || !matches!(id, Ir::Undefined | Ir::Null) && !matches!(&id, Ir::Text(value) if value.equals_ascii(b""))
                    || string(chat_id).is_none() { return Err(invalid_message()); }
            }
            MessageEdit::SetData { index, data } => {
                if let Some(at) = window_at_index(*index, floor, len) {
                    if !text(data) && history.is_record(floor + at, b).map_err(history_error)? { return Err(invalid_message()); }
                }
            }
            MessageEdit::Insert { index, .. } if window_splice_index(*index, floor, len).is_none() => return Ok(()),
            MessageEdit::Append { data, chat_id, .. } | MessageEdit::Insert { data, chat_id, .. }
                if !text(data) || string(chat_id).is_none() => return Err(invalid_message()),
            MessageEdit::Replace { messages } => {
                let text = risunest_ir::json::stringify(messages, b).map_err(|_| invalid_message())?.ok_or_else(invalid_message)?;
                let rows: Vec<Value> = serde_json::from_str(&string(&text).ok_or_else(invalid_message)?).map_err(|_| invalid_message())?;
                if rows.iter().any(|row| !row["data"].is_string()) { return Err(invalid_message()); }
                let mut original = Vec::with_capacity(len);
                for index in floor..history.len() {
                    let get = |key| history.row(index, Field(key), b).map(|value| stored(&value)).map_err(history_error);
                    let id = get("chatId")?;
                    original.push(if id.as_ref().and_then(Value::as_str).is_some_and(|id| !id.is_empty()) {
                        json!({ "chatId": id })
                    } else { json!({ "role": get("role")?, "data": get("data")? }) });
                }
                replacement = Some(list_origins(&row_keys(&original), &row_keys(&rows)).into_iter().map(|index| {
                    let at = index?;
                    match &self.replaced_origins {
                        Some(origins) => origins[at],
                        None => history.origin(floor + at).map(|origin| origin - floor),
                    }
                }).collect());
            }
            _ => {}
        }
        history.apply(edit, b).map_err(history_error)?;
        if let Some(origins) = replacement { self.replaced_origins = Some(origins); }
        else if let Some(origins) = &mut self.replaced_origins { edit_origins(origins, floor, edit); }
        Ok(())
    }

    fn plan(&self, source: &super::operation::StoredHistory, b: &Budget) -> Result<Option<PreparedMessages>, PreparationError> {
        use risunest_records::history::Piece;
        let mut plan = PreparedMessages { base_count: self.history.base_count(), ranges: Vec::new() };
        let mut next = self.history.floor();
        let mut inserted = Vec::new();
        let mut read = 0;
        let mut written = 0;
        let unique = |index| source.unique_id(index).map_err(|_| invalid_message());
        let mut add = |start: usize, mut base: Vec<Value>, rows: Vec<Value>, origins: Vec<Option<usize>>| -> Result<(), PreparationError> {
            if base == rows { return Ok(()); }
            for row in &rows {
                crate::persistent_store::generation::count_history_edit(&mut written, row).map_err(|_| invalid_message())?;
            }
            let before = if start > source.visibility_floor() { unique(start - 1)? } else { None };
            let mut anchors = Vec::new();
            if !plan.ranges.is_empty() && origins.first() == Some(&None) {
                let mut end = start.saturating_sub(1);
                for previous in plan.ranges.iter().rev() {
                    let gap = previous.start + previous.base.len();
                    for at in (gap..end).rev() {
                        b.work(1).map_err(|_| invalid_message())?;
                        if let Some(id) = unique(at)? { anchors.push(id); }
                    }
                    if let Some(index) = previous.origins.iter().rev().flatten().next() {
                        let at = previous.start + index;
                        if at < end {
                            if let Some(id) = unique(at)? { anchors.push(id); }
                        }
                        break;
                    }
                    end = previous.start;
                }
            }
            // A foreign deletion of one duplicate must never turn the other into the target.
            for (index, row) in base.iter_mut().enumerate() {
                if row["chatId"].as_str().is_some() && unique(start + index)?.is_none() { row["chatId"] = Value::Null; }
            }
            plan.ranges.push(PreparedRange { start, base, rows, origins, before, anchors });
            Ok(())
        };
        let base_row = |index, read: &mut usize| {
            let row = source.stored_row(index).map_err(|_| invalid_message())?;
            crate::persistent_store::generation::count_history_edit(read, &row).map_err(|_| invalid_message())?;
            Ok::<_, PreparationError>(row)
        };
        let gap = |start, end, inserted: &mut Vec<Value>| {
            let base = (start..end).map(|index| {
                b.work(1).map_err(|_| invalid_message())?;
                source.id_at(index).map(|id| json!({ "chatId": id })).map_err(|_| invalid_message())
            }).collect::<Result<Vec<_>, _>>()?;
            Ok::<_, PreparationError>((base, std::mem::take(inserted)))
        };
        for piece in self.history.changes() {
            let start = match piece {
                Piece::Inserted(row) => { inserted.push(stored(row).ok_or_else(invalid_message)?); continue; }
                Piece::Original(ref span) => span.start,
                Piece::Changed { origin, .. } => origin,
            };
            if next < start || !inserted.is_empty() {
                let (base, rows) = gap(next, start, &mut inserted)?;
                let origins = vec![None; rows.len()];
                add(next, base, rows, origins)?;
            }
            if let Piece::Original(span) = piece { next = span.end; continue; }
            let Piece::Changed { fields: Ir::Object(fields), .. } = piece else { return Err(invalid_message()); };
            let base = base_row(start, &mut read)?;
            let mut row = base.clone();
            let out = row.as_object_mut().ok_or_else(invalid_message)?;
            for (key, value) in fields.as_slice() {
                let key = saved_text(key);
                if let Some(value) = stored(value) { out.insert(key, value); }
                else { out.remove(&key); }
            }
            add(start, vec![base], vec![row], vec![Some(0)])?;
            next = start + 1;
        }
        if let Some(origins) = &self.replaced_origins {
            let kept: BTreeSet<_> = origins.iter().flatten().copied().collect();
            let (mut base, rows) = gap(next, self.history.base_count(), &mut inserted)?;
            for index in kept { base[index] = base_row(next + index, &mut read)?; }
            add(next, base, rows, origins.clone())?;
        } else if next < self.history.base_count() || !inserted.is_empty() {
            let (base, rows) = gap(next, self.history.base_count(), &mut inserted)?;
            let origins = vec![None; rows.len()];
            add(next, base, rows, origins)?;
        }
        Ok((!plan.ranges.is_empty()).then_some(plan))
    }
}

impl Edited {
    fn new(rows: Vec<Value>) -> Self { Self { origins: (0..rows.len()).map(Some).collect(), rows } }

    fn apply(&mut self, offset: usize, edit: &MessageEdit) -> Result<(), PreparationError> {
        if let MessageEdit::Replace { messages } = edit {
            let rows = replaced(messages).ok_or_else(|| PreparationError::Invalid("effect.message".into()))?;
            self.origins = list_origins(&row_keys(&self.rows), &row_keys(&rows)).into_iter().map(|at| self.origins[at?]).collect();
            self.rows = rows;
            return Ok(());
        }
        edit_rows(&mut self.rows, offset, edit)?;
        edit_origins(&mut self.origins, offset, edit);
        Ok(())
    }

    fn replacement(self, stored: &[Value], offset: usize) -> Option<PreparedMessages> {
        let (base, rows) = changed(stored, &self.rows)?;
        let origins = self.origins[rows.clone()].iter()
            .map(|origin| origin.and_then(|at| at.checked_sub(base.start)).filter(|at| *at < base.len())).collect();
        Some(PreparedMessages { base_count: offset + stored.len(), ranges: vec![PreparedRange {
            start: offset + base.start, before: base.start.checked_sub(1).and_then(|index| row_id(&stored[index])), anchors: Vec::new(),
            base: stored[base].to_vec(), rows: self.rows[rows].to_vec(), origins }] })
    }
}

/// The stored rows an edited list replaces and what takes their place, between the unchanged prefix and suffix.
pub(super) fn changed(stored: &[Value], rows: &[Value]) -> Option<(Range<usize>, Range<usize>)> {
    let start = stored.iter().zip(rows).take_while(|(stored, row)| stored == row).count();
    let end = stored[start..].iter().rev().zip(rows[start..].iter().rev()).take_while(|(stored, row)| stored == row).count();
    (start < stored.len() || start < rows.len()).then(|| (start..stored.len() - end, start..rows.len() - end))
}

// Retain the representable prefix if a later completed effect cannot be stored by this route. Every chat variable is
// stored as TS's next save stores it (`stored`), whether a trigger, CBS, lore or Lua wrote it.
pub(crate) fn preparation_variables(snapshot: &PreparationSnapshot, effects: &[Effect])
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    converted(snapshot, effects)
}

pub(crate) fn preparation_variables_with_view(snapshot: &PreparationSnapshot, effects: &[Effect], b: &Budget,
    view: Option<&mut Option<risunest_ir::history::HistoryRef>>) -> (PreparedVariablePlan, Result<(), PreparationError>) {
    converted_inner(snapshot, effects, Some(b), view)
}

/// The value of `unit` in the records the stage read. The persona is the selected one.
pub(super) fn read_record<'a>(snapshot: &'a PreparationSnapshot, unit: &RecordUnit) -> Option<&'a Value> {
    match unit {
        RecordUnit::Character(field) => snapshot.history.character.get(*field),
        RecordUnit::Persona(_) => super::inputs::selected_persona(&snapshot.root, &snapshot.history.conversation).0
            .and_then(|persona| persona.get("personaPrompt")),
        RecordUnit::LocalLore => snapshot.history.conversation.get("localLore"),
    }
}

pub(super) fn converted<'a>(snapshot: &PreparationSnapshot, effects: impl IntoIterator<Item = &'a Effect>)
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    converted_inner(snapshot, effects, None, None)
}

fn converted_inner<'a>(snapshot: &PreparationSnapshot, effects: impl IntoIterator<Item = &'a Effect>,
    budget: Option<&Budget>, view: Option<&mut Option<risunest_ir::history::HistoryRef>>)
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    let mut paged: Option<PagedEdits> = None;
    let mut plan = PreparedVariablePlan::default();
    let mut edited: Option<Edited> = None;
    let scriptstate = snapshot.history.conversation.get("scriptstate");
    let state = scriptstate.and_then(Value::as_object);
    let persona = selected_persona_id(&snapshot.root, &snapshot.history.conversation);
    let record = |plan: &mut PreparedVariablePlan, unit: Option<RecordUnit>, value: Option<Value>| -> Result<(), PreparationError> {
        let reserved = |unit: &RecordUnit| snapshot.record_units.as_ref().map_or(true, |units| units.contains(unit));
        // A write of a unit the reservation's guard does not hold declines.
        let unit = unit.filter(reserved).ok_or_else(|| PreparationError::Invalid("effect.record".into()))?;
        plan.selected_preset_id = snapshot.selected_preset_id.clone();
        if let Some(record) = plan.records.iter_mut().find(|record| record.unit == unit) {
            record.value = value;
            return Ok(());
        }
        let original = read_record(snapshot, &unit).cloned();
        plan.records.push(PreparedRecord { unit, value, original });
        Ok(())
    };
    let convert = |plan: &mut PreparedVariablePlan, edited: &mut Option<Edited>| -> Result<(), PreparationError> {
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
                Effect::PersonaPrompt { value } => {
                    // A removed or reselected persona keeps its prompt, as a unit another writer changed keeps its value.
                    let unit = RecordUnit::of("personaPrompt", persona);
                    if let Some(units) = &snapshot.record_units {
                        if units.iter().any(|reserved| matches!(reserved, RecordUnit::Persona(_)) && Some(reserved) != unit.as_ref()) {
                            continue;
                        }
                    }
                    record(plan, unit, stored(value))?;
                }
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
                    if let Some(b) = budget.filter(|_| snapshot.history.lua_history.is_some()) {
                        if paged.is_none() {
                            let source = snapshot.history.required_source(b).map_err(|error| history_error(error.into()))?;
                            paged = Some(PagedEdits { history: risunest_records::history::History::new(source), replaced_origins: None });
                        }
                        paged.as_mut().unwrap().apply(edit, b)?;
                    } else {
                        edited.get_or_insert_with(|| Edited::new(snapshot.history.messages.clone())).apply(snapshot.history.offset(), edit)?;
                    }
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
    if let (Some(edits), Some(b)) = (paged, budget) {
        match edits.plan(&snapshot.history, b) {
            Ok(messages) => {
                plan.messages = messages;
                if let Some(view) = view {
                    match edits.history.as_source(b) {
                        Ok(source) => *view = Some(source),
                        Err(error) if result.is_ok() => result = Err(history_error(error)),
                        Err(_) => {}
                    }
                }
            }
            Err(error) if result.is_ok() => result = Err(error),
            Err(_) => {}
        }
    } else if let Some(edited) = edited {
        if crate::persistent_store::generation::generation_history_fits(&edited.rows) {
            plan.messages = edited.replacement(&snapshot.history.messages, snapshot.history.offset());
        } else if result.is_ok() {
            result = Err(PreparationError::Invalid("effect.message".into()));
        }
    }
    (plan, result)
}

/// Only the data acknowledged by storage. The response stage keeps its original history and all its effects.
#[derive(Default)]
pub(super) struct SavedResponse {
    records: BTreeMap<RecordUnit, Option<Value>>,
    rows: BTreeMap<usize, String>,
    variables: BTreeMap<String, Option<Value>>,
    note: Option<Option<Value>>,
    patched_rows: BTreeSet<usize>,
    /// The index of the first history row in the store.
    offset: usize,
    /// The `chatId` a replaced message list finds the reply by.
    reply_id: String,
    /// The history row the reply takes, the row after the history for a new one. `None` for a reply without choices.
    reply_at: Option<usize>,
    /// The messages after another writer's change, with every message edit before the effect `from`.
    history: Option<Vec<Value>>,
    from: usize,
    /// The messages as the last stored edits that move them left them.
    slots: Option<Vec<Slot>>,
}

/// A message while the edits of the reply's scripts and output trigger are applied. `changes` are fields set over a
/// history row, or all the fields of a new one.
#[derive(Clone)]
struct Slot { origin: Origin, changes: Map<String, Value> }

/// A row stored whole names the history row it was, if any.
#[derive(Clone, Copy, PartialEq)]
enum Origin { New(Option<usize>), History(usize), Reply }

impl Origin {
    fn history(self) -> Option<usize> { match self { Self::New(from) => from, Self::History(index) => Some(index), Self::Reply => None } }
}

/// Whether the reply's edits reach past the text of the stored messages.
pub(super) fn edits_rows(effects: &[ResponseEffect]) -> bool {
    effects.iter().any(|effect| matches!(effect, ResponseEffect::Conversation(Effect::Message(edit)) if !matches!(edit, MessageEdit::SetData { .. })))
}

#[derive(PartialEq)]
enum ResponseWrite { Listener, RefreshChoice, Final }

impl SavedResponse {
    pub(super) fn new(reply_id: &str, offset: usize, reply_at: Option<usize>) -> Self {
        Self { reply_id: reply_id.to_owned(), offset, reply_at, ..Self::default() }
    }

    pub(super) fn apply_committed_changes(&mut self, changes: GenerationScriptVariables) {
        self.variables.extend(changes.changes);
        self.patched_rows.extend(changes.patched_rows.into_iter().filter_map(|row| match &self.slots {
            Some(slots) => match slots.get(row.checked_sub(self.offset)?)?.origin { Origin::History(index) => Some(self.offset + index), _ => None },
            None => Some(row),
        }));
    }

    /// Takes over the chat variables as they are stored now. Returns those that another writer changed.
    pub(super) fn observe_variables(&mut self, snapshot: &PreparationSnapshot, stored: &Map<String, Value>) -> Vec<(String, Option<Value>)> {
        let read = snapshot.history.conversation.get("scriptstate").and_then(Value::as_object);
        let names: BTreeSet<&String> = read.into_iter().flat_map(Map::keys).chain(self.variables.keys()).chain(stored.keys()).collect();
        let known = |name: &str| self.variables.get(name).map_or_else(|| read.and_then(|read| read.get(name)), Option::as_ref);
        let changed: Vec<_> = names.into_iter().filter(|name| known(name) != stored.get(*name))
            .map(|name| (name.clone(), stored.get(name).cloned())).collect();
        self.variables.extend(changed.iter().cloned());
        changed
    }

    /// The value of a variable as this response or another writer stored it since the snapshot.
    pub(super) fn variable(&self, name: &str) -> Option<Option<&Value>> { self.variables.get(&format!("${name}")).map(Option::as_ref) }

    /// The value of a record as this response stored it last, or read it.
    pub(super) fn record(&self, snapshot: &PreparationSnapshot, unit: &RecordUnit) -> Option<Value> {
        self.records.get(unit).cloned().unwrap_or_else(|| read_record(snapshot, unit).cloned())
    }

    /// Takes over a record as another writer stored it.
    pub(super) fn observe_record(&mut self, unit: RecordUnit, value: Option<Value>) { self.records.insert(unit, value); }

    /// Takes over the note of the chat as another writer stored it, over which the response writes its own.
    pub(super) fn observe_note(&mut self, note: Option<Value>) { self.note = Some(note); }

    /// Goes on over the stored messages after another writer's change, which hold the reply at `reply_at` and every message
    /// edit before the effect `from`.
    pub(super) fn rebase(&mut self, messages: Vec<Value>, reply_at: Option<usize>, from: usize) {
        self.rows.clear();
        self.patched_rows.clear();
        (self.reply_at, self.from) = (reply_at, from);
        self.slots = Some(self.stored_slots(&messages));
        self.history = Some(messages);
    }

    /// The history under the reply's message edits.
    pub(super) fn messages<'a>(&'a self, snapshot: &'a PreparationSnapshot) -> &'a [Value] {
        self.history.as_deref().unwrap_or(&snapshot.history.messages)
    }

    /// Whether [`Self::moves`] stores the message edits of `effects`, every one since the reply arrived.
    pub(super) fn moving(&self, effects: &[ResponseEffect]) -> bool { self.slots.is_some() || edits_rows(effects) }

    pub(super) fn listener<'a>(&self, snapshot: &PreparationSnapshot, effects: &'a [ResponseEffect], first_saved: bool, moving: bool)
        -> Result<(PreparedVariablePlan, Option<&'a Text>), PreparationError>
    {
        self.buffered_response_variables(snapshot, effects, if first_saved { ResponseWrite::RefreshChoice } else { ResponseWrite::Listener }, moving)
    }

    pub(super) fn acknowledge(&mut self, plan: PreparedVariablePlan, snapshot: &PreparationSnapshot) {
        self.records.extend(plan.records.into_iter().map(|record| (record.unit, record.value)));
        for (name, value) in plan.assignments {
            self.variables.insert(format!("${name}"), (!plan.removed.contains(&name)).then_some(value));
        }
        if let Some(note) = plan.note { self.note = Some(Some(note.value)); }
        if let Some(edits) = plan.reply_edits {
            let offset = snapshot.history.offset();
            let mut slots = self.slots.take().unwrap_or_else(|| self.stored_slots(self.messages(snapshot)));
            for range in edits.ranges.into_iter().rev() {
                let start = range.start - offset;
                let rows: Vec<_> = range.rows.into_iter().map(|row| match row {
                    EditedRow::New { row, base } => Slot { origin: Origin::New(base.and_then(|at| slots[start + at].origin.history())),
                        changes: match row { Value::Object(changes) => changes, _ => Map::new() } },
                    EditedRow::Stored { index, changes } => {
                        let mut slot = slots[index - offset].clone();
                        slot.changes.extend(changes);
                        slot
                    }
                    EditedRow::Reply => Slot { origin: Origin::Reply, changes: edits.reply_role.iter().map(|role| ("role".to_owned(), role.clone())).collect() },
                }).collect();
                slots.splice(start..start + range.base.len(), rows);
            }
            self.slots = Some(slots);
        }
        if let Some(messages) = plan.messages {
            for (index, mut row) in messages.ranges.into_iter().flat_map(|range| {
                (range.start - snapshot.history.offset()..).zip(range.rows)
            }) {
                let Some(Value::String(data)) = row.get_mut("data").map(Value::take) else { continue };
                if snapshot.history.messages[index]["data"].as_str() == Some(data.as_str()) {
                    self.rows.remove(&index);
                } else {
                    self.rows.insert(index, data);
                }
            }
        }
    }

    /// The effects not stored yet, without the message edits that [`Self::moves`] stores.
    pub(super) fn finish(&self, snapshot: &PreparationSnapshot, effects: &[ResponseEffect], moving: bool)
        -> Result<PreparedVariablePlan, PreparationError>
    {
        self.buffered_response_variables(snapshot, effects, ResponseWrite::Final, moving).map(|(plan, _)| plan)
    }

    fn buffered_response_variables<'a>(&self, snapshot: &PreparationSnapshot, effects: &'a [ResponseEffect], write: ResponseWrite, moving: bool)
        -> Result<(PreparedVariablePlan, Option<&'a Text>), PreparationError>
    {
        let mut writes = Vec::new();
        let mut edited = BTreeMap::new();
        let mut note = None;
        let mut primary = None;
        let stored = &snapshot.history.messages;
        let output = match write {
            ResponseWrite::Listener => None,
            ResponseWrite::RefreshChoice | ResponseWrite::Final => self.reply_at.map(|index| snapshot.history.offset() + index),
        };
        let invalid = || PreparationError::Invalid("effect.message".into());
        for effect in effects {
            match effect {
                ResponseEffect::Conversation(Effect::Message(_)) if moving => {}
                ResponseEffect::Conversation(effect @ (Effect::ChatVariable { .. } | Effect::CharacterValue { .. }
                    | Effect::CharacterField { .. } | Effect::PersonaPrompt { .. })) => writes.push(effect),
                ResponseEffect::Conversation(effect @ Effect::ChatField { field, .. }) if field.equals_ascii(b"localLore") => writes.push(effect),
                // The reply is paid for, so its note is stored as TS's next save writes any text.
                ResponseEffect::Conversation(Effect::ChatField { field, value }) if field.equals_ascii(b"note") => note = Some(value),
                ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index, data: Ir::Text(data) })) => {
                    // With no generated choice the old Continue tail is still an editable history row.
                    if output.is_some_and(|output| *index == output as f64) {
                        if write == ResponseWrite::RefreshChoice { primary = Some(data); }
                        continue;
                    }
                    let index = window_at_index(*index, snapshot.history.offset(), stored.len()).ok_or_else(invalid)?;
                    if !stored[index].is_object() { return Err(invalid()); }
                    edited.insert(index, saved_text(data));
                }
                ResponseEffect::AppendMessage(_) | ResponseEffect::SetMessage { .. } | ResponseEffect::Emotion(_) => {}
                ResponseEffect::Conversation(_) => return Err(PreparationError::Invalid("effect".into())),
            }
        }

        let (mut plan, result) = converted(snapshot, writes);
        result?;
        if let Some(value) = note {
            let original = self.note.clone().unwrap_or_else(|| snapshot.history.conversation.get("note").cloned());
            plan.selected_preset_id = snapshot.selected_preset_id.clone();
            plan.note = Some(PreparedNote { value: self::stored(value).unwrap_or(Value::Null), original });
        }
        plan.records.retain_mut(|record| {
            if let Some(saved) = self.records.get(&record.unit) {
                if &record.value == saved { return false; }
                record.original = saved.clone();
            }
            true
        });
        if !self.variables.is_empty() {
            plan.malformed_scriptstate = None;
            for (key, original) in &mut plan.original {
                if let Some(saved) = self.variables.get(key) { *original = saved.clone(); }
            }
        }
        if write != ResponseWrite::Final && plan.malformed_scriptstate.is_none() {
            let mut seen = BTreeSet::new();
            if plan.assignments.iter().rev().all(|(name, value)| !seen.insert(name)
                || plan.original[&format!("${name}")].as_ref() == (!plan.removed.contains(name)).then_some(value)) {
                plan.assignments.clear();
                plan.original.clear();
                plan.removed.clear();
            }
        }

        edited.retain(|index, data| {
            let current = self.rows.get(index).map(String::as_str).or_else(|| stored[*index]["data"].as_str());
            current != Some(data.as_str())
        });
        if let (Some(&start), Some(&last)) = (edited.keys().next(), edited.keys().next_back()) {
            // Only the final write needs a suffix reaching the reply.
            let end = if write == ResponseWrite::Final { stored.len() } else { last + 1 };
            let mut base = stored[start..end].to_vec();
            for (&index, data) in self.rows.range(start..end) {
                base[index - start]["data"] = Value::String(data.clone());
            }
            let mut rows = base.clone();
            for (index, data) in edited { rows[index - start]["data"] = Value::String(data); }
            let before = start.checked_sub(1).and_then(|index| row_id(&stored[index]));
            let origins = (0..rows.len()).map(Some).collect();
            let start = snapshot.history.offset() + start;
            plan.patched_rows.extend(self.patched_rows.range(start..start + rows.len()).copied());
            plan.messages = Some(PreparedMessages { base_count: snapshot.history.total(),
                ranges: vec![PreparedRange { start, base, rows, origins, before, anchors: Vec::new() }] });
        }
        Ok((plan, primary))
    }

    /// The rows in the store before any edit that moves them, with the reply in its place.
    fn stored_slots(&self, messages: &[Value]) -> Vec<Slot> {
        let length = messages.len();
        (0..self.reply_at.map_or(length, |at| length.max(at + 1))).map(|index| Slot { origin: self.origin(index),
            changes: self.rows.get(&index).map(|data| ("data".to_owned(), data.clone().into())).into_iter().collect() }).collect()
    }

    fn origin(&self, index: usize) -> Origin { if self.reply_at == Some(index) { Origin::Reply } else { Origin::History(index) } }

    /// Every message edit since the reply arrived as one range over the stored rows and the reply, by the index rules of
    /// `risunest_records::edits::edit_window_messages`. A reply its scripts have not appended yet is the last row. `None`
    /// while no edit moves a message, or when they are all stored. Nothing declines here, because the reply is paid for: a
    /// value the store cannot hold is stored as TS's next save writes it.
    pub(super) fn moves(&self, snapshot: &PreparationSnapshot, effects: &[ResponseEffect]) -> Result<Option<ReplyEdits>, PreparationError> {
        if !self.moving(effects) { return Ok(None); }
        let rows = self.messages(snapshot);
        let offset = snapshot.history.offset();
        if self.reply_at.is_some_and(|at| at > rows.len()) { return Err(PreparationError::Invalid("effect.message".into())); }
        let object = |origin| match origin { Origin::History(index) => rows[index].is_object(), _ => true };
        let value = |data: &Ir| stored(data).unwrap_or(Value::Null);
        let added = |role: &MessageRole, data: &Ir, chat_id: &Text| {
            let mut row = Map::new();
            row.insert("role".into(), role_name(role).into());
            row.insert("data".into(), value(data));
            row.insert("chatId".into(), saved_text(chat_id).into());
            Slot { origin: Origin::New(None), changes: row }
        };
        let reply = || Slot { origin: Origin::Reply, changes: Map::new() };
        let id = |slot: &Slot| match (slot.changes.get("chatId"), slot.origin) {
            (_, Origin::Reply) => Some(self.reply_id.clone()),
            (Some(id), _) => id.as_str().map(str::to_owned),
            (None, Origin::History(index)) => row_id(&rows[index]),
            (None, Origin::New(_)) => None,
        };
        let recovery = &snapshot.history.conversation["rerollRecovery"];
        let count_ahead = |slots: &[Slot]| {
            let anchor = recovery["anchorId"].as_str().filter(|anchor| !anchor.is_empty());
            let start = match anchor.and_then(|anchor| slots.iter().position(|slot| id(slot).as_deref() == Some(anchor))) {
                Some(at) => at + 1,
                None => usize::try_from(recovery["startIndex"].as_u64()?).ok()?.saturating_sub(offset),
            };
            Some(slots.len().saturating_sub(start))
        };
        let mut ahead = None;
        let mut slots: Vec<_> = (0..rows.len()).map(|index| Slot { origin: self.origin(index), changes: Map::new() }).collect();
        let mut waiting = self.reply_at == Some(rows.len());
        for effect in effects.iter().skip(self.from) {
            let edit = match effect {
                ResponseEffect::Conversation(Effect::Message(edit)) => edit,
                ResponseEffect::AppendMessage(_) if waiting => { ahead = count_ahead(&slots); slots.push(reply()); waiting = false; continue }
                // A continued reply is written as the character's.
                ResponseEffect::SetMessage { message: Ir::Object(message), .. } => {
                    let role = message.as_slice().iter().find(|(field, _)| field.equals_ascii(b"role")).map(|(_, role)| value(role));
                    if let Some(slot) = slots.iter_mut().find(|slot| slot.origin == Origin::Reply) {
                        if slot.changes.get("role") != role.as_ref() { slot.changes.remove("role"); }
                    }
                    continue
                }
                _ => continue,
            };
            let length = slots.len();
            let mut set = |index: f64, field: &str, value: Value| {
                if let Some(slot) = window_at_index(index, offset, length).map(|at| &mut slots[at]).filter(|slot| object(slot.origin)) {
                    slot.changes.insert(field.to_owned(), value);
                }
            };
            match edit {
                MessageEdit::SetData { index, data } => set(*index, "data", value(data)),
                MessageEdit::SetId { index, chat_id } => set(*index, "chatId", saved_text(chat_id).into()),
                MessageEdit::SetRole { index, role } => set(*index, "role", role_name(role).into()),
                MessageEdit::Cut { start, end } => {
                    let range = window_slice(*start, *end, offset, length);
                    slots.truncate(range.end);
                    slots.drain(..range.start);
                }
                MessageEdit::Remove { index } => {
                    if let Some(at) = window_splice_index(*index, offset, length).filter(|at| *at < length) { slots.remove(at); }
                }
                MessageEdit::Append { role, data, chat_id } => slots.push(added(role, data, chat_id)),
                MessageEdit::Insert { index, role, data, chat_id } => {
                    if let Some(at) = window_splice_index(*index, offset, length) { slots.insert(at, added(role, data, chat_id)); }
                }
                MessageEdit::Replace { messages } =>
                    slots = self.replaced_slots(rows, &slots, self.reply_at.is_some() && !waiting, messages),
                _ => return Err(PreparationError::Invalid("effect".into())),
            }
        }
        if waiting { ahead = count_ahead(&slots); slots.push(reply()); }
        // The response stage holds the reply's text.
        for slot in slots.iter_mut().filter(|slot| slot.origin == Origin::Reply) { slot.changes.retain(|field, _| field == "role"); }

        let base = self.slots.clone().unwrap_or_else(|| self.stored_slots(rows));
        let holds = |saved: &Slot, field: &str, value: &Value| match (saved.changes.get(field), saved.origin) {
            (Some(saved), _) => saved == value,
            (None, Origin::History(index)) => !self.patched_rows.contains(&(offset + index)) && rows[index].get(field) == Some(value),
            (None, _) => false,
        };
        // A reply without choices writes its timings on the last message, so the range takes in a message that has them.
        let timed = rows.len().checked_sub(1).filter(|last| self.reply_at.is_none()
            && rows[*last].pointer("/generationInfo/stageTiming").is_some_and(Value::is_object)).map(Origin::History);
        let kept = |(saved, slot): &(&Slot, &Slot)| saved.origin == slot.origin && Some(slot.origin) != timed && match slot.origin {
            Origin::New(_) => saved.changes == slot.changes,
            _ => slot.changes.iter().all(|(field, value)| holds(saved, field, value)),
        };
        let start = base.iter().zip(&slots).take_while(kept).count();
        let end = base[start..].iter().rev().zip(slots[start..].iter().rev()).take_while(kept).count();
        if start + end == base.len() && start + end == slots.len() { return Ok(None); }
        let mut places = vec![None; rows.len()];
        for (at, slot) in base.iter().enumerate() { if let Origin::History(index) = slot.origin { places[index] = Some(at); } }
        let mut was = vec![None; rows.len()];
        for (at, slot) in base[start..base.len() - end].iter().enumerate() { if let Some(index) = slot.origin.history() { was[index] = Some(at); } }
        let replaced = base[start..base.len() - end].iter().map(id).collect();
        let before = start.checked_sub(1).and_then(|at| id(&base[at]));
        let at = slots.iter().position(|slot| slot.origin == Origin::Reply);
        let reply_role = at.and_then(|at| slots[at].changes.remove("role"));
        let last = slots.len() - end;
        Ok(Some(ReplyEdits { base_count: offset + base.len(), ranges: vec![ReplyRange { start: offset + start, base: replaced, before, anchors: Vec::new(),
            rows: slots.drain(start..last).map(|Slot { origin, mut changes }| match origin {
                Origin::New(from) => {
                    move_partial_row(&mut changes, |index| Some(offset + (*places.get(index.checked_sub(offset)?)?)?));
                    EditedRow::New { row: Value::Object(changes), base: from.and_then(|index| was[index]) }
                }
                Origin::Reply => EditedRow::Reply,
                Origin::History(index) => match places[index] {
                    Some(at) => {
                        changes.retain(|field, value| !holds(&base[at], field, &*value));
                        EditedRow::Stored { index: offset + at, changes }
                    }
                    // A replaced list can bring back a message whose removal is stored.
                    None => {
                        let mut row = rows[index].clone();
                        if let Some(fields) = row.as_object_mut() {
                            move_partial_row(fields, |_| None);
                            fields.extend(changes);
                        }
                        EditedRow::New { row, base: was[index] }
                    }
                },
            }).collect() }], reply: at.map(|at| offset + at), reply_role, ahead }))
    }

    /// The rows of a replaced list. A stored message or the reply is found by its id, and a stored one keeps its row
    /// when no more than its text and role changed. The others are stored whole.
    fn replaced_slots(&self, rows: &[Value], slots: &[Slot], mut reply: bool, messages: &Ir) -> Vec<Slot> {
        let Some(Value::Array(replacement)) = stored(messages) else { return Vec::new() };
        let before: Vec<_> = slots.iter().map(|slot| match slot.origin {
            Origin::Reply => RowKey { id: Some(&self.reply_id), role: None, data: None },
            origin => RowKey::of(|name| slot.changes.get(name).or_else(|| match origin { Origin::History(index) => rows[index].get(name), _ => None })),
        }).collect();
        let froms: Vec<_> = list_origins(&before, &row_keys(&replacement)).into_iter().map(|at| slots[at?].origin.history()).collect();
        let mut ids: BTreeMap<&str, Option<usize>> = BTreeMap::new();
        for (index, row) in rows.iter().enumerate().filter(|(index, _)| self.reply_at != Some(*index)) {
            if let Some(id) = row["chatId"].as_str() { ids.entry(id).and_modify(|index| *index = None).or_insert(Some(index)); }
        }
        replacement.into_iter().zip(froms).map(|(row, from)| {
            let Value::Object(mut row) = row else { return Slot { origin: Origin::New(from), changes: Map::new() } };
            let id = row.get("chatId").and_then(Value::as_str).unwrap_or_default();
            if std::mem::take(&mut reply) {
                if id == self.reply_id {
                    row.retain(|field, _| field == "role");
                    return Slot { origin: Origin::Reply, changes: row };
                }
                reply = true;
            }
            let origin = ids.get_mut(id).and_then(Option::take).filter(|index| rows[*index].as_object().is_some_and(|stored| {
                let fixed = |row: &Map<String, Value>| row.keys().filter(|field| !matches!(field.as_str(), "data" | "role")).count();
                fixed(stored) == fixed(&row) && row.iter().all(|(field, value)|
                    matches!(field.as_str(), "data" | "role") || stored.get(field) == Some(value))
            }));
            match origin {
                Some(index) => {
                    row.retain(|field, _| matches!(field.as_str(), "data" | "role"));
                    Slot { origin: Origin::History(index), changes: row }
                }
                None => Slot { origin: Origin::New(from), changes: row },
            }
        }).collect()
    }
}

#[cfg(test)]
pub(crate) fn buffered_response_variables(snapshot: &PreparationSnapshot, effects: Vec<ResponseEffect>,
    committed_index: Option<usize>) -> Result<PreparedVariablePlan, PreparationError>
{
    let saved = SavedResponse::new("", snapshot.history.offset(), committed_index.map(|index| index - snapshot.history.offset()));
    let mut plan = saved.finish(snapshot, &effects, saved.moving(&effects))?;
    plan.reply_edits = saved.moves(snapshot, &effects)?;
    Ok(plan)
}
