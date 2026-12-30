use super::{inputs::{PreparationError, PreparationSnapshot}, root_defaults};
use crate::persistent_store::generation::{count_history_edit, move_partial_row, remove_field, GenerationScriptVariables, MAX_HISTORY_BYTES};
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

/// The message edits of a script: the rows with the IDs `base`, from `start` among `base_count`, become `rows`. The rows
/// between two edits are part of them, since the store places all of them by what they follow.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreparedMessages {
    pub base_count: usize,
    pub start: usize,
    pub base: Vec<Option<String>>,
    /// The ID of the row before them.
    pub before: Option<String>,
    pub rows: Vec<EditedRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EditedRow {
    /// A row stored whole. `base` is the index of the row whose place it takes, if any.
    New { row: Value, base: Option<usize> },
    /// The row stored at this absolute index, without the fields `removed` and with `changes` set over it.
    Stored { index: usize, changes: Map<String, Value>, removed: Vec<String> },
    Reply,
}

impl EditedRow {
    fn untouched(index: usize) -> Self { Self::Stored { index, changes: Map::new(), removed: Vec::new() } }

    fn is_untouched(&self, at: usize) -> bool {
        matches!(self, Self::Stored { index, changes, removed } if *index == at && changes.is_empty() && removed.is_empty())
    }

    /// `row` in the place of `old`, which is stored at `index`.
    fn over(index: usize, old: &Value, row: Value) -> Self {
        match (old, row) {
            (Value::Object(old), Value::Object(mut row)) => {
                let removed = old.keys().filter(|field| !row.contains_key(*field)).cloned().collect();
                row.retain(|field, value| old.get(field) != Some(value));
                Self::Stored { index, changes: row, removed }
            }
            (_, row) => Self::New { row, base: Some(index) },
        }
    }
}

pub(crate) fn set_fields(fields: &mut Map<String, Value>, changes: &Map<String, Value>, removed: &[String]) {
    for field in removed { remove_field(fields, field); }
    fields.extend(changes.iter().map(|(field, value)| (field.clone(), value.clone())));
}

impl PreparedMessages {
    /// The edits that turn the rows `stored`, the first of which is at `offset`, into `rows`. `origins` tells which of them
    /// each of `rows` was.
    pub(crate) fn between(stored: &[Value], rows: Vec<Value>, origins: &[Option<usize>], offset: usize) -> Option<Self> {
        let (base, kept) = changed(stored, &rows)?;
        let rows = rows.into_iter().zip(origins).skip(kept.start).take(kept.len()).map(|(row, origin)| match origin.filter(|at| base.contains(at)) {
            Some(at) => EditedRow::over(offset + at, &stored[at], row),
            None => EditedRow::New { row, base: None },
        }).collect();
        Some(Self { base_count: offset + stored.len(), start: offset + base.start, before: base.start.checked_sub(1).and_then(|at| row_id(&stored[at])),
            base: stored[base].iter().map(row_id).collect(), rows })
    }

    /// The history's row count once the edits are stored.
    pub(crate) fn count(&self) -> usize { self.base_count - self.base.len() + self.rows.len() }

    /// The ID that one of `rows` then has.
    pub(crate) fn id<'a>(&'a self, row: &'a EditedRow) -> Option<&'a str> {
        match row {
            EditedRow::New { row, .. } => row["chatId"].as_str(),
            EditedRow::Stored { changes, .. } if changes.contains_key("chatId") => changes["chatId"].as_str(),
            EditedRow::Stored { removed, .. } if removed.iter().any(|field| field == "chatId") => None,
            EditedRow::Stored { index, .. } => self.base.get(index.checked_sub(self.start)?)?.as_deref(),
            EditedRow::Reply => None,
        }.filter(|id| !id.is_empty())
    }

    /// Makes the edits in the rows they were planned on, the first of which is at `offset`. `None` when a row is missing.
    pub(crate) fn apply(self, rows: &mut Vec<Value>, offset: usize) -> Option<()> {
        let start = self.start.checked_sub(offset)?;
        let end = start.checked_add(self.base.len()).filter(|end| *end <= rows.len())?;
        let edited = self.rows.into_iter().map(|row| match row {
            EditedRow::New { row, .. } => Some(row),
            EditedRow::Stored { index, changes, removed } => {
                let mut row = rows.get(index.checked_sub(offset)?)?.clone();
                if let Some(fields) = row.as_object_mut() { set_fields(fields, &changes, &removed); }
                Some(row)
            }
            EditedRow::Reply => None,
        }).collect::<Option<Vec<_>>>()?;
        rows.splice(start..end, edited);
        Some(())
    }
}

/// The message edits around a stored reply, which is one of the rows when they reach it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReplyEdits {
    pub messages: PreparedMessages,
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

    /// Reads the IDs between the first and the last changed row, and of the stored rows only what an edit writes over.
    fn plan(&self, source: &super::operation::StoredHistory, b: &Budget) -> Result<Option<PreparedMessages>, PreparationError> {
        use risunest_ir::history::Projection;
        use risunest_records::history::Piece;
        let floor = self.history.floor();
        let base_count = self.history.base_count();
        let (mut start, mut end) = (floor, base_count);
        let mut pieces: VecDeque<_> = self.history.changes().collect();
        if let Some(Piece::Original(span)) = pieces.front().filter(|piece| matches!(piece, Piece::Original(span) if span.start == start)) {
            start = span.end;
            pieces.pop_front();
        }
        if let Some(Piece::Original(span)) = pieces.back().filter(|piece| matches!(piece, Piece::Original(span) if span.end == end)) {
            end = span.start;
            pieces.pop_back();
        }
        let original = |index, field| -> Result<Option<Value>, PreparationError> {
            Ok(stored(&self.history.original(index, field, b).map_err(history_error)?))
        };
        let mut rows = Vec::new();
        if let Some(origins) = &self.replaced_origins {
            // The rows at both ends that are in their place as they are stored stay, whichever row each of them was.
            let mut list = pieces.drain(..).zip(origins).map(|(piece, origin)| {
                let Piece::Inserted(row) = piece else { return Err(invalid_message()) };
                Ok((stored(row).ok_or_else(invalid_message)?, origin.map(|at| floor + at)))
            }).collect::<Result<VecDeque<(Value, Option<usize>)>, _>>()?;
            let same = |row: Option<&(Value, Option<usize>)>, index| match row {
                Some((row, _)) => original(index, Projection::Full).map(|old| old.as_ref() == Some(row)),
                None => Ok(false),
            };
            while start < end && same(list.front(), start)? { list.pop_front(); start += 1; }
            while start < end && same(list.back(), end - 1)? { list.pop_back(); end -= 1; }
            for (row, origin) in list {
                rows.push(match origin.filter(|index| (start..end).contains(index)) {
                    Some(index) => EditedRow::over(index, &original(index, Projection::Full)?.ok_or_else(invalid_message)?, row),
                    None => EditedRow::New { row, base: None },
                });
            }
        }
        for piece in pieces {
            match piece {
                Piece::Original(span) => for index in span {
                    b.work(1).map_err(|error| history_error(error.into()))?;
                    rows.push(EditedRow::untouched(index));
                },
                Piece::Changed { origin, fields } => {
                    let mut changes = Map::new();
                    for (key, value) in fields.stored_fields() {
                        let (key, value) = (saved_text(key), stored(value).ok_or_else(invalid_message)?);
                        let field = ["role", "data", "chatId"].into_iter().find(|field| *field == key).ok_or_else(invalid_message)?;
                        if original(origin, Projection::Field(field))?.as_ref() != Some(&value) { changes.insert(key, value); }
                    }
                    rows.push(EditedRow::Stored { index: origin, changes, removed: Vec::new() });
                }
                Piece::Inserted(row) => rows.push(EditedRow::New { row: stored(row).ok_or_else(invalid_message)?, base: None }),
            }
        }
        let kept = rows.iter().enumerate().take_while(|(at, row)| row.is_untouched(start + at)).count();
        rows.drain(..kept);
        start += kept;
        while end > start && rows.last().is_some_and(|row| row.is_untouched(end - 1)) {
            rows.pop();
            end -= 1;
        }
        if start == end && rows.is_empty() { return Ok(None); }

        let mut bytes = 0;
        for row in &rows {
            match row {
                EditedRow::New { row, .. } => count_history_edit(&mut bytes, row),
                EditedRow::Stored { changes, .. } => changes.values().try_for_each(|value| count_history_edit(&mut bytes, value)),
                EditedRow::Reply => Ok(()),
            }.map_err(|_| invalid_message())?;
        }
        let mut id = |index| {
            b.work(1).map_err(|error| history_error(error.into()))?;
            let id = source.id_at(index).map_err(|_| invalid_message())?;
            bytes += std::mem::size_of::<EditedRow>() + id.as_ref().map_or(0, String::len);
            if bytes > MAX_HISTORY_BYTES { return Err(invalid_message()); }
            Ok(id)
        };
        let before = if start > floor { id(start - 1)? } else { None };
        let base = (start..end).map(id).collect::<Result<_, _>>()?;
        Ok(Some(PreparedMessages { base_count, start, base, before, rows }))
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
        PreparedMessages::between(stored, self.rows, &self.origins, offset)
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
pub(crate) fn preparation_variables<'a>(snapshot: &PreparationSnapshot, effects: impl IntoIterator<Item = &'a Effect>)
    -> (PreparedVariablePlan, Result<(), PreparationError>)
{
    converted(snapshot, effects, None, None)
}

pub(crate) fn preparation_variables_with_view(snapshot: &PreparationSnapshot, effects: &[Effect], b: &Budget,
    view: Option<&mut Option<risunest_ir::history::HistoryRef>>) -> (PreparedVariablePlan, Result<(), PreparationError>) {
    converted(snapshot, effects, Some(b), view)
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

fn converted<'a>(snapshot: &PreparationSnapshot, effects: impl IntoIterator<Item = &'a Effect>,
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
    history: Option<(risunest_ir::history::HistoryRef, Budget)>,
    from: usize,
    /// The messages as the last stored edits that move them left them.
    slots: Option<Slots>,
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

/// Positions of the reply and of acknowledged moves, in the order in which the script sees them.
/// Untouched runs carry no messages. A point change splits just the run containing it.
#[derive(Clone)]
enum SlotRun {
    Original(Range<usize>),
    Row(Slot),
}

impl SlotRun {
    fn len(&self) -> usize {
        match self { Self::Original(run) => run.len(), Self::Row(_) => 1 }
    }

    fn slot(&self, at: usize) -> std::borrow::Cow<'_, Slot> {
        match self {
            Self::Original(run) => std::borrow::Cow::Owned(Slot { origin: Origin::History(run.start + at), changes: Map::new() }),
            Self::Row(row) => std::borrow::Cow::Borrowed(row),
        }
    }
}

#[derive(Clone)]
struct Slots {
    runs: Vec<SlotRun>,
    len: usize,
}

impl Slots {
    fn initial(len: usize) -> Self {
        let runs = if len == 0 { Vec::new() } else { vec![SlotRun::Original(0..len)] };
        Self { runs, len }
    }

    fn split(&mut self, at: usize) -> usize {
        if at == self.len { return self.runs.len(); }
        if self.len == self.runs.len() { return at; }
        let mut start = 0;
        for (index, run) in self.runs.iter_mut().enumerate() {
            if start == at { return index; }
            if start + run.len() > at {
                let SlotRun::Original(range) = run else { unreachable!("split inside a run") };
                let middle = range.start + (at - start);
                let after = middle..range.end;
                range.end = middle;
                self.runs.insert(index + 1, SlotRun::Original(after));
                return index + 1;
            }
            start += run.len();
        }
        unreachable!("slot boundary")
    }

    fn splice(&mut self, range: Range<usize>, rows: Vec<Slot>) {
        let start = self.split(range.start);
        let end = self.split(range.end);
        self.len = self.len - range.len() + rows.len();
        let mut runs: Vec<SlotRun> = Vec::new();
        for row in rows {
            match (row.origin, runs.last_mut()) {
                (Origin::History(index), Some(SlotRun::Original(run))) if row.changes.is_empty() && run.end == index => run.end += 1,
                (Origin::History(index), _) if row.changes.is_empty() => runs.push(SlotRun::Original(index..index + 1)),
                _ => runs.push(SlotRun::Row(row)),
            }
        }
        self.runs.splice(start..end, runs);
    }

    fn push(&mut self, row: Slot) {
        self.runs.push(SlotRun::Row(row));
        self.len += 1;
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = std::borrow::Cow<'_, Slot>> {
        self.runs.iter().flat_map(|run| (0..run.len()).map(move |at| run.slot(at)))
    }

    fn get(&self, index: usize) -> Option<std::borrow::Cow<'_, Slot>> {
        let mut at = index;
        let runs = if self.runs.len() == self.len {
            at = 0;
            self.runs.get(index..)?
        } else { &self.runs };
        for run in runs {
            if at < run.len() { return Some(run.slot(at)); }
            at -= run.len();
        }
        None
    }

    fn row(&self, at: usize) -> std::borrow::Cow<'_, Slot> { self.get(at).expect("existing message slot") }

    fn edit(&mut self, at: usize) -> &mut Slot {
        let index = self.split(at);
        self.split(at + 1);
        if let SlotRun::Original(range) = &self.runs[index] {
            let slot = Slot { origin: Origin::History(range.start), changes: Map::new() };
            self.runs[index] = SlotRun::Row(slot);
        }
        let SlotRun::Row(slot) = &mut self.runs[index] else { unreachable!("single slot") };
        slot
    }

    fn position(&self, origin: Origin) -> Option<usize> {
        let mut at = 0;
        for run in &self.runs {
            match run {
                SlotRun::Row(slot) if slot.origin == origin => return Some(at),
                SlotRun::Original(range) => if let Origin::History(index) = origin {
                    if range.contains(&index) { return Some(at + index - range.start); }
                },
                _ => {}
            }
            at += run.len();
        }
        None
    }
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

    /// Compares the messages as a script reads them, with the fields that a stored row of the snapshot leaves out.
    pub(super) fn with_history(mut self, source: Option<risunest_ir::history::HistoryRef>, budget: &Budget) -> Self {
        self.history = source.map(|source| (source, budget.clone()));
        self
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
    pub(super) fn rebase_history(&mut self, source: risunest_ir::history::HistoryRef, reply_at: Option<usize>,
        from: usize, budget: &Budget) -> Result<(), risunest_ir::stage::StageError> {
        budget.check()?;
        let floor = source.floor();
        if floor > source.len() || reply_at.is_some_and(|at| !(floor..source.len()).contains(&at)) {
            return Err(risunest_ir::stage::StageError::Invalid("history-gap".into()));
        }
        self.rows.clear();
        self.patched_rows.clear();
        self.offset = floor;
        self.reply_at = reply_at.map(|index| index - floor);
        self.from = from;
        self.slots = Some(self.stored_slots(source.len() - floor));
        self.history = Some((source, budget.clone()));
        Ok(())
    }

    fn length(&self, snapshot: &PreparationSnapshot) -> usize {
        self.history.as_ref().map_or_else(|| snapshot.history.total(), |(source, _)| source.len()) - self.offset
    }

    fn row(&self, snapshot: &PreparationSnapshot, index: usize) -> Result<Value, PreparationError> {
        let index = self.offset + index;
        match &self.history {
            Some((source, budget)) => {
                let row = source.read(index, risunest_ir::history::Projection::Full, budget).map_err(|_| invalid_message())?;
                stored(&row).ok_or_else(invalid_message)
            }
            None => snapshot.history.stored_row(index).map_err(|_| invalid_message()),
        }
    }

    fn id(&self, snapshot: &PreparationSnapshot, index: usize) -> Result<Option<String>, PreparationError> {
        let index = self.offset + index;
        match &self.history {
            Some((source, budget)) => {
                let id = source.read(index, risunest_ir::history::Projection::Field("chatId"), budget).map_err(|_| invalid_message())?;
                Ok(match id { Ir::Text(text) => Some(saved_text(&text)), _ => None })
            }
            None => snapshot.history.id_at(index).map_err(|_| invalid_message()),
        }
    }

    fn id_before(&self, snapshot: &PreparationSnapshot, index: usize) -> Result<Option<String>, PreparationError> {
        index.checked_sub(1).map_or(Ok(None), |index| self.id(snapshot, index))
    }

    fn slot_id(&self, snapshot: &PreparationSnapshot, slot: &Slot) -> Result<Option<String>, PreparationError> {
        match (slot.origin, slot.changes.get("chatId")) {
            (Origin::Reply, _) => Ok(Some(self.reply_id.clone())),
            (_, Some(id)) => Ok(id.as_str().map(str::to_owned)),
            (Origin::History(index), None) => self.id(snapshot, index),
            _ => Ok(None),
        }
    }

    fn stored_slots(&self, length: usize) -> Slots {
        let mut slots = Slots::initial(self.reply_at.map_or(length, |at| length.max(at + 1)));
        if let Some(at) = self.reply_at { slots.edit(at).origin = Origin::Reply; }
        for (&at, data) in &self.rows { slots.edit(at).changes.insert("data".into(), data.clone().into()); }
        slots
    }

    /// An empty choice updates existing timing on its owned tail, even beside a distant edit.
    pub(super) fn include_tail(&self, snapshot: &PreparationSnapshot, index: usize, plan: &mut PreparedVariablePlan)
        -> Result<(), PreparationError> {
        let tail = self.offset + index;
        if let Some(edits) = &mut plan.reply_edits {
            edits.reply = Some(tail);
            return Ok(());
        }
        if !self.row(snapshot, index)?.pointer("/generationInfo/stageTiming").is_some_and(Value::is_object) { return Ok(()); }
        let before = self.id_before(snapshot, index)?;
        let messages = plan.messages.get_or_insert_with(|| PreparedMessages { base_count: self.offset + self.length(snapshot), start: tail,
            base: Vec::new(), before, rows: Vec::new() });
        for at in messages.start + messages.base.len()..=tail {
            messages.base.push(self.id(snapshot, at - self.offset)?);
            messages.rows.push(EditedRow::untouched(at));
        }
        Ok(())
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
            let offset = self.offset;
            let mut slots = self.slots.take().unwrap_or_else(|| self.stored_slots(self.length(snapshot)));
            let PreparedMessages { start, base, rows, .. } = edits.messages;
            let rows = rows.into_iter().map(|row| match row {
                EditedRow::New { row, base } => Slot { origin: Origin::New(base.and_then(|at| slots.row(at - offset).origin.history())),
                    changes: match row { Value::Object(changes) => changes, _ => Map::new() } },
                EditedRow::Stored { index, changes, .. } => {
                    let mut slot = slots.row(index - offset).into_owned();
                    slot.changes.extend(changes);
                    slot
                }
                EditedRow::Reply => Slot { origin: Origin::Reply, changes: edits.reply_role.iter().map(|role| ("role".to_owned(), role.clone())).collect() },
            }).collect();
            slots.splice(start - offset..start - offset + base.len(), rows);
            self.slots = Some(slots);
        }
        if let Some(messages) = plan.messages {
            for row in messages.rows {
                let EditedRow::Stored { index, changes, .. } = row else { continue };
                if let Some(Value::String(data)) = changes.get("data") { self.rows.insert(index - self.offset, data.clone()); }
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
        let length = self.length(snapshot);
        let output = match write {
            ResponseWrite::Listener => None,
            ResponseWrite::RefreshChoice | ResponseWrite::Final => self.reply_at.map(|index| self.offset + index),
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
                    let index = window_at_index(*index, self.offset, length).ok_or_else(invalid)?;
                    edited.insert(index, saved_text(data));
                }
                ResponseEffect::AppendMessage(_) | ResponseEffect::SetMessage { .. } | ResponseEffect::Emotion(_) => {}
                ResponseEffect::Conversation(_) => return Err(PreparationError::Invalid("effect".into())),
            }
        }

        let (mut plan, result) = preparation_variables(snapshot, writes);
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

        let mut changes = BTreeMap::new();
        for (index, data) in edited {
            if !self.is_record(snapshot, index)? { return Err(invalid()); }
            let current = match self.rows.get(&index) { Some(saved) => Some(saved.clone().into()), None => self.original_field(snapshot, index, "data")? };
            let data = Value::String(data);
            if current.as_ref() != Some(&data) { changes.insert(index, data); }
        }
        if let (Some((&first, _)), Some((&last, _))) = (changes.first_key_value(), changes.last_key_value()) {
            plan.messages = Some(PreparedMessages { base_count: self.offset + length, start: self.offset + first,
                base: (first..=last).map(|index| self.id(snapshot, index)).collect::<Result<_, _>>()?, before: self.id_before(snapshot, first)?,
                rows: (first..=last).map(|index| EditedRow::Stored { index: self.offset + index, removed: Vec::new(),
                    changes: changes.remove(&index).map(|data| ("data".to_owned(), data)).into_iter().collect() }).collect() });
        }
        Ok((plan, primary))
    }

    /// Every message edit since the reply arrived over the stored rows and the reply, by the index rules of
    /// `risunest_records::edits::edit_window_messages`. A reply its scripts have not appended yet is the last row. `None`
    /// while no edit moves a message, or when they are all stored. Nothing declines here, because the reply is paid for: a
    /// value the store cannot hold is stored as TS's next save writes it.
    pub(super) fn moves(&self, snapshot: &PreparationSnapshot, effects: &[ResponseEffect]) -> Result<Option<ReplyEdits>, PreparationError> {
        if !self.moving(effects) { return Ok(None); }
        let (offset, length) = (self.offset, self.length(snapshot));
        if self.reply_at.is_some_and(|at| at > length) { return Err(invalid_message()); }
        let value = |data: &Ir| stored(data).unwrap_or(Value::Null);
        let added = |role: &MessageRole, data: &Ir, chat_id: &Text| {
            let mut row = Map::new();
            row.insert("role".into(), role_name(role).into());
            row.insert("data".into(), value(data));
            row.insert("chatId".into(), saved_text(chat_id).into());
            Slot { origin: Origin::New(None), changes: row }
        };
        let reply = || Slot { origin: Origin::Reply, changes: Map::new() };
        let recovery = &snapshot.history.conversation["rerollRecovery"];
        let count_ahead = |slots: &Slots| -> Result<Option<usize>, PreparationError> {
            if let Some(anchor) = recovery["anchorId"].as_str().filter(|anchor| !anchor.is_empty()) {
                for at in 0..slots.len {
                    if self.slot_id(snapshot, &slots.row(at))?.as_deref() == Some(anchor) {
                        return Ok(Some(slots.len - at - 1));
                    }
                }
            }
            Ok(recovery["startIndex"].as_u64().and_then(|start| usize::try_from(start).ok())
                .map(|start| slots.len.saturating_sub(start.saturating_sub(offset))))
        };
        let mut ahead = None;
        let mut slots = Slots::initial(length);
        let mut waiting = self.reply_at == Some(length);
        if let Some(at) = self.reply_at.filter(|_| !waiting) { *slots.edit(at) = reply(); }
        for effect in effects.iter().skip(self.from) {
            let edit = match effect {
                ResponseEffect::Conversation(Effect::Message(edit)) => edit,
                ResponseEffect::AppendMessage(_) if waiting => { ahead = count_ahead(&slots)?; slots.push(reply()); waiting = false; continue }
                ResponseEffect::SetMessage { message: Ir::Object(message), .. } => {
                    let role = message.as_slice().iter().find(|(field, _)| field.equals_ascii(b"role")).map(|(_, role)| value(role));
                    if let Some(at) = slots.position(Origin::Reply) {
                        let slot = slots.edit(at);
                        if slot.changes.get("role") != role.as_ref() { slot.changes.remove("role"); }
                    }
                    continue
                }
                _ => continue,
            };
            let count = slots.len;
            let mut set = |index: f64, field: &str, value: Value| -> Result<(), PreparationError> {
                if let Some(at) = window_at_index(index, offset, count) {
                    let slot = slots.edit(at);
                    if let Origin::History(original) = slot.origin {
                        if !self.is_record(snapshot, original)? { return Ok(()); }
                    }
                    slot.changes.insert(field.to_owned(), value);
                }
                Ok(())
            };
            match edit {
                MessageEdit::SetData { index, data } => set(*index, "data", value(data))?,
                MessageEdit::SetId { index, chat_id } => set(*index, "chatId", saved_text(chat_id).into())?,
                MessageEdit::SetRole { index, role } => set(*index, "role", role_name(role).into())?,
                MessageEdit::Cut { start, end } => {
                    let range = window_slice(*start, *end, offset, count);
                    slots.splice(range.end..count, Vec::new());
                    slots.splice(0..range.start, Vec::new());
                }
                MessageEdit::Remove { index } => {
                    if let Some(at) = window_splice_index(*index, offset, count).filter(|at| *at < count) {
                        slots.splice(at..at + 1, Vec::new());
                    }
                }
                MessageEdit::Append { role, data, chat_id } => slots.push(added(role, data, chat_id)),
                MessageEdit::Insert { index, role, data, chat_id } => {
                    if let Some(at) = window_splice_index(*index, offset, count) { slots.splice(at..at, vec![added(role, data, chat_id)]); }
                }
                MessageEdit::Replace { messages } =>
                    slots = self.replaced_slots(snapshot, &slots, self.reply_at.is_some() && !waiting, messages)?,
                _ => return Err(PreparationError::Invalid("effect".into())),
            }
        }
        if waiting { ahead = count_ahead(&slots)?; slots.push(reply()); }
        let at = slots.position(Origin::Reply);
        if let Some(at) = at { slots.edit(at).changes.retain(|field, _| field == "role"); }
        let initial;
        let base = match &self.slots {
            Some(base) => base,
            None => { initial = self.stored_slots(length); &initial }
        };
        // A reply without choices writes its timings on the last message, so the edits take in a message that has them.
        let timed = if self.reply_at.is_none() && length != 0 && self.row(snapshot, length - 1)?
            .pointer("/generationInfo/stageTiming").is_some_and(Value::is_object) { Some(Origin::History(length - 1)) } else { None };
        let kept = |saved: &Slot, slot: &Slot| -> Result<bool, PreparationError> {
            if saved.origin != slot.origin || Some(slot.origin) == timed { return Ok(false); }
            if matches!(slot.origin, Origin::New(_)) { return Ok(saved.changes == slot.changes); }
            for (field, value) in &slot.changes {
                if !self.holds(snapshot, saved, field, value)? { return Ok(false); }
            }
            Ok(true)
        };
        let (mut start, mut end) = (0, 0);
        for (saved, slot) in base.iter().zip(slots.iter()) {
            if !kept(&saved, &slot)? { break; }
            start += 1;
        }
        for (saved, slot) in base.iter().rev().zip(slots.iter().rev()).take(base.len.min(slots.len) - start) {
            if !kept(&saved, &slot)? { break; }
            end += 1;
        }
        if start + end == base.len && start + end == slots.len { return Ok(None); }

        // Where the replaced history rows are, and whether they are still stored as such.
        let mut was = BTreeMap::new();
        let mut replaced = Vec::new();
        for (at, slot) in base.iter().enumerate().take(base.len - end).skip(start) {
            if let Some(index) = slot.origin.history() { was.insert(index, (at, matches!(slot.origin, Origin::History(_)))); }
            replaced.push(self.slot_id(snapshot, &slot)?);
        }
        let before = match start.checked_sub(1) { Some(at) => self.slot_id(snapshot, &base.row(at))?, None => None };
        let mut rows = Vec::new();
        for slot in slots.iter().take(slots.len - end).skip(start) {
            let Slot { origin, mut changes } = slot.into_owned();
            rows.push(match origin {
                Origin::New(from) => {
                    move_partial_row(&mut changes, |index| Some(offset + base.position(Origin::History(index.checked_sub(offset)?))?));
                    EditedRow::New { row: Value::Object(changes), base: from.and_then(|index| Some(offset + was.get(&index)?.0)) }
                }
                Origin::Reply => EditedRow::Reply,
                Origin::History(index) => match was.get(&index) {
                    Some(&(at, true)) => {
                        let mut changed = Map::new();
                        for (field, value) in changes {
                            if !self.holds(snapshot, &base.row(at), &field, &value)? { changed.insert(field, value); }
                        }
                        EditedRow::Stored { index: offset + at, changes: changed, removed: Vec::new() }
                    }
                    // A replaced list can bring back a message whose removal is stored.
                    place => {
                        let mut row = self.row(snapshot, index)?;
                        if let Some(fields) = row.as_object_mut() {
                            move_partial_row(fields, |_| None);
                            fields.extend(changes);
                        }
                        EditedRow::New { row, base: place.map(|(at, _)| offset + at) }
                    }
                },
            });
        }
        let reply_role = at.and_then(|at| slots.row(at).changes.get("role").cloned());
        Ok(Some(ReplyEdits { messages: PreparedMessages { base_count: offset + base.len, start: offset + start, base: replaced, before, rows },
            reply: at.map(|at| offset + at), reply_role, ahead }))
    }

    fn holds(&self, snapshot: &PreparationSnapshot, saved: &Slot, field: &str, value: &Value) -> Result<bool, PreparationError> {
        Ok(match (saved.changes.get(field), saved.origin) {
            (Some(saved), _) => saved == value,
            (None, Origin::History(index)) => !self.patched_rows.contains(&(self.offset + index))
                && self.original_field(snapshot, index, field)?.as_ref() == Some(value),
            (None, _) => false,
        })
    }

    fn is_record(&self, snapshot: &PreparationSnapshot, index: usize) -> Result<bool, PreparationError> {
        match &self.history {
            Some((source, budget)) => source.is_record(self.offset + index, budget).map_err(|_| invalid_message()),
            None => Ok(snapshot.history.stored_row_masked(self.offset + index, risunest_ir::history::HistoryMask {
                data: true, role: true, chat_id: true,
            }).map_err(|_| invalid_message())?.is_object()),
        }
    }

    fn original_field(&self, snapshot: &PreparationSnapshot, index: usize, name: &str) -> Result<Option<Value>, PreparationError> {
        let key = match name { "role" => "role", "data" => "data", "chatId" => "chatId", _ => return Err(invalid_message()) };
        if let Some((source, budget)) = &self.history {
            let value = source.read(self.offset + index, risunest_ir::history::Projection::Field(key), budget)
                .map_err(|_| invalid_message())?;
            return Ok(stored(&value));
        }
        let mut row = snapshot.history.stored_row_masked(self.offset + index, risunest_ir::history::HistoryMask {
            role: key != "role", data: key != "data", chat_id: key != "chatId",
        }).map_err(|_| invalid_message())?;
        Ok(row.get_mut(name).map(Value::take))
    }

    /// A true replacement uses the producer's ID queues. Only ID-less rows match by role and text.
    fn replaced_slots(&self, snapshot: &PreparationSnapshot, slots: &Slots, mut reply: bool, messages: &Ir) -> Result<Slots, PreparationError> {
        let Some(Value::Array(replacement)) = stored(messages) else { return Ok(Slots::initial(0)) };
        let mut before = Vec::new();
        for at in 0..slots.len {
            let slot = slots.row(at);
            let id = self.slot_id(snapshot, &slot)?;
            let field = |name: &str| -> Result<Option<String>, PreparationError> {
                if id.as_ref().is_some_and(|id| !id.is_empty()) { return Ok(None); }
                let value = match slot.changes.get(name) {
                    Some(value) => Some(value.clone()),
                    None => match slot.origin {
                        Origin::History(index) => self.original_field(snapshot, index, name)?,
                        _ => None,
                    }
                };
                Ok(match value { Some(Value::String(value)) => Some(value), _ => None })
            };
            let (role, data) = (field("role")?, field("data")?);
            before.push((id, role, data));
        }
        let keys: Vec<_> = before.iter().map(|(id, role, data)| RowKey {
            id: id.as_deref().filter(|id| !id.is_empty()), role: role.as_deref(), data: data.as_deref(),
        }).collect();
        let froms = list_origins(&keys, &row_keys(&replacement));
        drop(keys);
        drop(before);
        let mut ids = BTreeMap::<String, Option<usize>>::new();
        for index in 0..self.length(snapshot) {
            if self.reply_at == Some(index) { continue; }
            if let Some(id) = self.id(snapshot, index)? { ids.entry(id).and_modify(|index| *index = None).or_insert(Some(index)); }
        }
        let mut result = Vec::new();
        for (row, from) in replacement.into_iter().zip(froms) {
            let from = from.and_then(|index| slots.row(index).origin.history());
            let Value::Object(mut row) = row else {
                result.push(Slot { origin: Origin::New(from), changes: Map::new() });
                continue;
            };
            let id = row.get("chatId").and_then(Value::as_str).unwrap_or_default();
            if reply && id == self.reply_id {
                reply = false;
                row.retain(|field, _| field == "role");
                result.push(Slot { origin: Origin::Reply, changes: row });
                continue;
            }
            if let Some(index) = ids.get_mut(id).and_then(Option::take) {
                let original = self.row(snapshot, index)?;
                let fixed = |row: &Map<String, Value>| row.keys().filter(|field| !matches!(field.as_str(), "data" | "role")).count();
                if original.as_object().is_some_and(|stored| fixed(stored) == fixed(&row) && row.iter().all(|(field, value)|
                    matches!(field.as_str(), "data" | "role") || stored.get(field) == Some(value))) {
                    row.retain(|field, _| matches!(field.as_str(), "data" | "role"));
                    result.push(Slot { origin: Origin::History(index), changes: row });
                    continue;
                }
            }
            result.push(Slot { origin: Origin::New(from), changes: row });
        }
        let mut slots = Slots::initial(0);
        slots.splice(0..0, result);
        Ok(slots)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_edit_of_a_message_list_meets_the_run_of_its_message() {
        fn read<'a>(slots: impl Iterator<Item = std::borrow::Cow<'a, Slot>>) -> Vec<(Option<usize>, usize)> {
            slots.map(|slot| (slot.origin.history(), slot.changes.len())).collect()
        }
        let row = |origin, changed| Slot { origin, changes: (0..changed).map(|field| (field.to_string(), Value::Null)).collect() };
        // One run, a row at each place between two runs, and rows alone.
        for edited in 0..32_usize {
            let mut slots = Slots::initial(5);
            let mut list: Vec<_> = (0..5).map(|index| (Some(index), 0)).collect();
            for at in (0..5).filter(|at| edited & (1 << at) != 0) {
                slots.edit(at).changes.insert("0".into(), Value::Null);
                list[at].1 = 1;
            }
            assert_eq!(read(slots.iter()), list);
            for start in 0..=5 {
                for end in start..=5 {
                    for rows in [vec![], vec![row(Origin::New(Some(9)), 1)], vec![row(Origin::History(7), 0), row(Origin::History(8), 0), row(Origin::Reply, 0)]] {
                        let (mut slots, mut list) = (slots.clone(), list.clone());
                        list.splice(start..end, read(rows.iter().map(std::borrow::Cow::Borrowed)));
                        slots.splice(start..end, rows);
                        slots.push(row(Origin::New(None), 2));
                        list.push((None, 2));
                        assert_eq!((read(slots.iter()), slots.len), (list.clone(), list.len()), "{edited:05b}, {start}..{end}");
                        assert!(slots.get(list.len()).is_none());
                        for at in 0..list.len() {
                            assert_eq!(read(slots.get(at).into_iter()), [list[at]], "{edited:05b}, {start}..{end}, {at}");
                            let origin = slots.row(at).origin;
                            assert_eq!(slots.position(origin), Some(at), "{edited:05b}, {start}..{end}, {at}");
                            let mut slots = slots.clone();
                            slots.edit(at).changes.insert("edited".into(), Value::Null);
                            let mut list = list.clone();
                            list[at].1 += 1;
                            assert_eq!(read(slots.iter()), list, "{edited:05b}, {start}..{end}, {at}");
                        }
                    }
                }
            }
        }
    }
}
