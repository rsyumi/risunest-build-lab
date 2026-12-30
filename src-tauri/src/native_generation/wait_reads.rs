//! What other writers stored while a run waited, as the changes the run reads from then on.

use super::{inputs::PreparationSnapshot, operation::StoredHistory, request_triggers};
use super::preparation_effects::{saved_text, selected_persona_id, stored, RecordUnit, CHARACTER_RECORD_FIELDS};
use crate::persistent_store::{generation::{is_partial, move_partial_row, past_history_limit, Waited, WaitedMessages}, script_access::UnitFence};
use crate::native_script::cloned_field;
use risunest_ir::{chat::copy_value, json::parse_json, stage::{Effect, MessageEdit, StageError}, Budget, OwnedVec, Text, Value as Ir};
use risunest_ir::history::{HistoryRef, HistorySource, Projection};
use risunest_records::{edits::window_at_index, history::{History, Piece}};
use serde_json::{Map, Value};
use std::{borrow::Cow, collections::HashMap, sync::Arc};

pub(super) type StoreWaits = Arc<dyn Fn(i64, Option<&WaitedMessages>, &[RecordFence]) -> crate::persistent_store::StoreResult<Option<Waited>> + Send + Sync>;

/// Finds nothing new while the store refuses the read, as when the chat is gone or the store is busy or closed. The messages
/// read before are still complete then, and the next wait reads again. Messages of another writer that cannot be read end
/// the run.
pub(super) fn read_wait(store: &StoreWaits, seen: i64, messages: Option<&WaitedMessages>, fences: &[RecordFence])
    -> Result<Option<Waited>, StageError> {
    match store(seen, messages, fences) {
        Err(error) if past_history_limit(&error) => Err(StageError::Limit("history-limit".into())),
        Err(error) if Waited::left_unread(&error) => Err(StageError::History("history-wait".into())),
        waited => Ok(waited.ok().flatten()),
    }
}

/// Closes the reader of `older` once a wait has read newer messages, so that a send never keeps two. The request triggers of
/// a script that began with those messages still read them.
pub(super) fn leave(older: &StoredHistory, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<(), StageError> {
    if request_triggers::may_apply(snapshot) { return older.detach(budget); }
    if let Some(source) = &older.lua_history { source.release(); }
    Ok(())
}

/// The root's `globalChatVariables` and the conversation's `GLGlobalVariables`.
pub(super) type Globals = [Value; 2];

pub(super) fn globals(shared: Option<Value>, own: Option<Value>) -> Globals {
    [shared, own].map(|values| values.unwrap_or_else(|| Map::new().into()))
}

pub(super) fn ir(value: &Value, budget: &Budget) -> Result<Ir, StageError> {
    let text = serde_json::to_string(value).map_err(|_| StageError::Invalid(Cow::Borrowed("records")))?;
    Ok(parse_json(&text, budget)?)
}

/// `value` of the `scriptstate` field `key`, or nothing for a field that is no variable. `None` is a removed one.
pub(super) fn variable(key: &str, value: Option<&Value>, budget: &Budget) -> Result<Option<Effect>, StageError> {
    let Some(name) = key.strip_prefix('$') else { return Ok(None) };
    let value = match value { Some(value) => ir(value, budget)?, None => Ir::Undefined };
    Ok(Some(Effect::ChatVariable { name: Text::from_str(name, budget)?, value }))
}

/// The variables that a script stored at a wait and wrote again after it, as the store holds them. The trigger reads them
/// before the last writes of the script, since it drops a write of the value it has.
pub(super) fn rewritten<'a>(script: &[Effect], held: impl Fn(&str) -> Option<Option<&'a Value>>, budget: &Budget) -> Result<Vec<Effect>, StageError> {
    let mut last = HashMap::new();
    for effect in script { if let Effect::ChatVariable { name, value } = effect { last.insert(saved_text(name), stored(value)); } }
    let mut effects = Vec::new();
    for (name, value) in last {
        let Some(held) = held(&name).filter(|held| *held != value.as_ref()) else { continue };
        effects.extend(variable(&format!("${name}"), held, budget)?);
    }
    Ok(effects)
}

/// What the macros of a trigger's scripts take over from `changed`. The variables and the trigger's own edits come with
/// each call, and the description and the lorebook of the character stay those of the trigger's copy.
pub(super) fn beside_trigger(changed: &[Effect]) -> Vec<&Effect> {
    changed.iter().filter(|effect| match effect {
        Effect::ChatVariable { .. } => false,
        Effect::Message(edit) => matches!(edit, MessageEdit::Replace { .. }),
        Effect::CharacterValue { field, .. } => !cloned_field(field),
        _ => true,
    }).collect()
}

pub(super) fn global_variables(globals: &Globals, budget: &Budget) -> Result<Effect, StageError> {
    Ok(Effect::GlobalVariables { shared: ir(&globals[0], budget)?, own: ir(&globals[1], budget)? })
}

fn put(record: &mut Value, field: &str, value: Option<Value>) {
    let Some(fields) = record.as_object_mut() else { return };
    match value { Some(value) => { fields.insert(field.to_owned(), value); } None => { fields.shift_remove(field); } }
}

pub(super) fn put_note(snapshot: &mut PreparationSnapshot, note: StoredNote) {
    for (field, value) in ["note", "authorNotePreset"].into_iter().zip(note) { put(&mut snapshot.history.conversation, field, value); }
}

pub(super) fn put_persona(root: &mut Value, id: &str, value: Option<Value>) {
    let persona = root.get_mut("personas").and_then(Value::as_array_mut).and_then(|personas| personas.iter_mut().find(|persona| persona["id"] == id));
    if let Some(persona) = persona { put(persona, "personaPrompt", value.clone()); }
    if root.get("personaPrompt").is_some() { put(root, "personaPrompt", value); }
}

pub(super) fn put_record(snapshot: &mut PreparationSnapshot, unit: &RecordUnit, value: Option<Value>) {
    match unit {
        RecordUnit::Character(field) => put(&mut snapshot.history.character, field, value),
        RecordUnit::LocalLore => put(&mut snapshot.history.conversation, "localLore", value),
        RecordUnit::Persona(id) => put_persona(&mut snapshot.root, id, value),
    }
}

/// The note and the records as a waiting send last read them, by which it finds what others changed.
pub(super) struct FieldReads { note: Note, fences: Vec<RecordFence> }

/// What others changed of them.
#[derive(Default)]
pub(super) struct FieldChanges {
    /// The note that is stored now, over which the send writes its own.
    pub note: Option<StoredNote>,
    pub records: Vec<(RecordUnit, Option<Value>)>,
    pub effects: Vec<Effect>,
}

impl FieldReads {
    pub(super) fn new(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Self, StageError> {
        Ok(Self { note: Note::read(stored_note(&snapshot.history.conversation), snapshot.root.get("authorNotePresets"), budget)?,
            fences: record_units(selected_persona_id(&snapshot.root, &snapshot.history.conversation)).map(|unit| (unit, None)).collect() })
    }

    pub(super) fn fences(&self) -> &[RecordFence] { &self.fences }

    /// Takes over what a read found. The send keeps the note and the lorebook that it wrote itself, as `own` says, and
    /// reads a later value of any other record. `held` is the value it last read or stored of one.
    pub(super) fn take(&mut self, conversation_id: &str, read: FieldsRead, own: OwnFields, held: impl Fn(&RecordUnit) -> Option<Value>, budget: &Budget)
        -> Result<FieldChanges, StageError> {
        let mut changes = FieldChanges::default();
        let note = Note::read(read.note, read.presets.as_ref(), budget)?;
        if note != self.note && (!own.note || super::interaction::scripted(conversation_id, &note.stored)) {
            if !own.note {
                let value = note.shown.as_ref().map_or(Ok(Ir::Undefined), |note| ir(note, budget))?;
                changes.effects.push(Effect::ChatField { field: Text::from_str("note", budget)?, value });
            }
            changes.note = Some(note.stored.clone());
            self.note = note;
        }
        for ((unit, fence), value) in read.records {
            if unit == RecordUnit::LocalLore && own.lore { continue; }
            if let Some((_, known)) = self.fences.iter_mut().find(|(known, _)| *known == unit) { *known = fence; }
            if held(&unit) == value { continue; }
            changes.effects.push(record_effect(&unit, value.as_ref(), budget)?);
            changes.records.push((unit, value));
        }
        Ok(changes)
    }
}

/// The note, the notes it can be linked to, and the records that were written, as the store holds them.
pub(super) struct FieldsRead { pub note: StoredNote, pub presets: Option<Value>, pub records: Vec<(RecordFence, Option<Value>)> }

/// Which fields the send wrote itself.
#[derive(Clone, Copy, Default)]
pub(super) struct OwnFields { pub note: bool, pub lore: bool }

impl OwnFields {
    pub(super) fn of<'a>(effects: impl IntoIterator<Item = &'a Effect>) -> Self {
        let mut own = Self::default();
        for effect in effects {
            let Effect::ChatField { field, .. } = effect else { continue };
            own.note |= field.equals_ascii(b"note");
            own.lore |= field.equals_ascii(b"localLore");
        }
        own
    }
}

/// The message edits a waiting send has not stored: those its trigger holds, and those of the trigger's script.
pub(super) struct OwnEdits<'a> { pub held: Vec<&'a Effect>, pub script: Vec<&'a Effect> }

/// Rebased held writes for the trigger and a snapshot including them for the running script.
pub(super) struct FollowedEdits { pub trigger: Vec<Effect>, pub held: Vec<Effect>, pub script: Vec<Effect> }

impl OwnEdits<'_> {
    pub(super) fn is_empty(&self) -> bool { message_edits(self.held.iter().chain(&self.script).copied()).next().is_none() }

    /// Whether another list keeps the places of the edits.
    pub(super) fn follow(&self) -> bool { message_edits(self.held.iter().chain(&self.script).copied()).all(follows) }

    pub(super) fn over(&self, started: &HistoryRef, current: &HistoryRef, budget: &Budget) -> Result<FollowedEdits, StageError> {
        let layers = [message_edits(self.held.iter().copied()).collect(), message_edits(self.script.iter().copied()).collect()];
        let [held, edits] = moved_history(started, current, layers, budget)?;
        let mut trigger = Vec::new();
        for effect in &held { trigger.push(effect.copy(budget)?); }
        let mut script = vec![Effect::ObservedHistory { source: after_edits(current, &held, budget)? }];
        script.extend(edits);
        Ok(FollowedEdits { trigger, held, script })
    }
}

fn invalid() -> StageError { StageError::Invalid(Cow::Borrowed("effect")) }

/// The chat's own note and its link to a note of the root.
pub(super) type StoredNote = [Option<Value>; 2];

pub(super) fn stored_note(conversation: &Value) -> StoredNote { ["note", "authorNotePreset"].map(|field| conversation.get(field).cloned()) }

/// A chat's note with the text it shows, which a link takes from the root.
#[derive(Default, PartialEq)]
pub(super) struct Note { pub stored: StoredNote, pub shown: Option<Value> }

impl Note {
    pub(super) fn read(stored_note: StoredNote, presets: Option<&Value>, budget: &Budget) -> Result<Self, StageError> {
        let mut conversation = Map::new();
        for (field, value) in ["note", "authorNotePreset"].into_iter().zip(&stored_note) {
            if let Some(value) = value { conversation.insert(field.to_owned(), value.clone()); }
        }
        let conversation = ir(&Value::Object(conversation), budget)?;
        let root = ir(&presets.map_or_else(|| Value::Object(Map::new()), |presets| serde_json::json!({ "authorNotePresets": presets })), budget)?;
        let binding = risunest_records::author_note::Binding::from_records(&root, &conversation, budget)?;
        let shown = risunest_records::author_note::resolve(binding.as_ref(), conversation.get(b"note", budget)?, budget)?.and_then(stored);
        Ok(Self { stored: stored_note, shown })
    }
}

/// What other writers can change of a record, by which a later read finds out whether they did.
pub(super) type RecordFence = (RecordUnit, Option<UnitFence>);

/// Every record scripts write. `persona` is the ID of the selected one.
pub(super) fn record_units(persona: Option<&str>) -> impl Iterator<Item = RecordUnit> {
    CHARACTER_RECORD_FIELDS.into_iter().map(RecordUnit::Character).chain([RecordUnit::LocalLore])
        .chain(persona.map(|id| RecordUnit::Persona(id.to_owned())))
}

/// The write that gives a script or trigger the `value` another writer stored.
pub(super) fn record_effect(unit: &RecordUnit, value: Option<&Value>, budget: &Budget) -> Result<Effect, StageError> {
    let text = |text: &str| Text::from_str(text, budget);
    let read = || value.map_or(Ok(Ir::Undefined), |value| ir(value, budget));
    Ok(match unit {
        RecordUnit::Persona(_) => Effect::PersonaPrompt { value: read()? },
        RecordUnit::LocalLore => Effect::ChatField { field: text("localLore")?, value: read()? },
        RecordUnit::Character(field @ ("name" | "firstMessage" | "backgroundHTML")) =>
            Effect::CharacterField { field: text(field)?, value: text(value.and_then(Value::as_str).unwrap_or_default())? },
        RecordUnit::Character(field) => Effect::CharacterValue { field: text(field)?, value: read()? },
    })
}

pub(super) fn message_edits<'a>(effects: impl IntoIterator<Item = &'a Effect>) -> impl Iterator<Item = &'a MessageEdit> {
    effects.into_iter().filter_map(|effect| match effect { Effect::Message(edit) => Some(edit), _ => None })
}

/// Whether the edit goes on standing for its message when another writer changes the list. TypeScript keeps the list of a
/// run that removed, moved, inserted or replaced messages as it was, and refuses its edits then.
pub(super) fn follows(edit: &MessageEdit) -> bool {
    matches!(edit, MessageEdit::SetData { .. } | MessageEdit::SetRole { .. } | MessageEdit::Append { .. })
}

/// The positions of the touched rows only. A second occurrence anywhere in the visible
/// conversation makes an ID ambiguous, even if the other occurrence was never edited.
pub(super) struct HistoryPlaces(OwnedVec<(usize, Option<usize>)>);

struct Occurrences {
    id: Text,
    before: usize,
    now: Option<usize>,
    duplicate: bool,
}

fn compare(a: &Text, b: &Text) -> std::cmp::Ordering {
    a.len_units().cmp(&b.len_units()).then_with(|| a.units().cmp(b.units()))
}

fn same(left: &Ir, right: &Ir, budget: &Budget) -> Result<bool, StageError> {
    budget.work(1)?;
    Ok(match (left, right) {
        (Ir::Undefined, Ir::Undefined) | (Ir::Null, Ir::Null) => true,
        (Ir::Bool(a), Ir::Bool(b)) => a == b,
        (Ir::Number(a), Ir::Number(b)) => a == b,
        (Ir::Text(a), Ir::Text(b)) => {
            budget.work(a.len_units().min(b.len_units()))?;
            a == b
        }
        (Ir::Array(a), Ir::Array(b)) if a.as_slice().len() == b.as_slice().len() => {
            for (a, b) in a.as_slice().iter().zip(b.as_slice()) {
                if !same(a, b, budget)? { return Ok(false); }
            }
            true
        }
        (Ir::Object(a), Ir::Object(b)) if a.as_slice().len() == b.as_slice().len() => {
            // A peer can rebuild the same object in another key order.
            let mut fields = OwnedVec::new(budget)?;
            for ((key, value), (other, item)) in a.as_slice().iter().zip(b.as_slice()) {
                budget.work(key.len_units())?;
                let item = if key == other { item } else {
                    let depth = b.as_slice().len().ilog2() as usize + 1;
                    if fields.as_slice().is_empty() {
                        for (name, item) in b.as_slice() {
                            budget.work((name.len_units() + 1).saturating_mul(depth))?;
                            fields.push((name, item))?;
                        }
                        fields.as_mut_slice().sort_unstable_by(|a, b| compare(a.0, b.0));
                    }
                    budget.work((key.len_units() + 1).saturating_mul(depth))?;
                    let Ok(i) = fields.as_slice().binary_search_by(|(name, _)| compare(name, key)) else { return Ok(false) };
                    fields.as_slice()[i].1
                };
                if !same(value, item, budget)? { return Ok(false); }
            }
            true
        }
        _ => false,
    })
}

impl HistoryPlaces {
    pub(super) fn new(started: &HistoryRef, current: &HistoryRef, touched: impl IntoIterator<Item = usize>, budget: &Budget)
        -> Result<Self, StageError> {
        let (mut places, mut ids) = (OwnedVec::new(budget)?, OwnedVec::new(budget)?);
        let id = Projection::Field("chatId");
        for at in touched {
            if !(started.floor()..started.len()).contains(&at) { return Err(invalid()); }
            places.push((at, None))?;
            if let Ir::Text(id) = started.read(at, id, budget)? {
                if id.len_units() != 0 { ids.push(Occurrences { id, before: 0, now: None, duplicate: false })?; }
            }
        }
        if places.as_slice().is_empty() { return Ok(Self(places)); }
        ids.as_mut_slice().sort_unstable_by(|a, b| compare(&a.id, &b.id));
        let hit = |ids: &[Occurrences], value: &Ir| match value {
            Ir::Text(value) => ids.binary_search_by(|entry| compare(&entry.id, value)).ok(),
            _ => None,
        };
        let mut aligned = started.floor() == current.floor() && started.len() == current.len();
        let anonymous = ids.as_slice().is_empty();
        let mut check = |source: &HistoryRef, at: usize, before: bool| -> Result<Option<Ir>, StageError> {
            if !(source.floor()..source.len()).contains(&at) { return Ok(None); }
            let value = source.read(at, id, budget)?;
            if let Some(i) = hit(ids.as_slice(), &value) {
                let entry = &mut ids.as_mut_slice()[i];
                if before { entry.before += 1; } else if entry.now.replace(at).is_some() { entry.duplicate = true; }
            }
            Ok(Some(value))
        };
        let length = |view: &HistoryRef| view.len() - view.floor();
        for index in 0..length(started).max(length(current)) {
            if anonymous && !aligned { break; }
            budget.work(1)?;
            let left = check(started, started.floor() + index, true)?;
            let right = check(current, current.floor() + index, false)?;
            if aligned { aligned = same(&left.ok_or_else(invalid)?, &right.ok_or_else(invalid)?, budget)?; }
        }
        let unchanged = |at: usize| -> Result<bool, StageError> {
            let row = started.read(at, Projection::Full, budget)?;
            let mut read = stored(&row).filter(is_partial);
            // A message without the fields that no stage reads is compared in those it has.
            if let Some(fields) = read.as_mut().and_then(Value::as_object_mut) {
                move_partial_row(fields, |_| None);
                return Ok(read == stored(&current.read(at, Projection::Prompt, budget)?));
            }
            same(&row, &current.read(at, Projection::Full, budget)?, budget)
        };
        for (at, place) in places.as_mut_slice() {
            if let Some(i) = hit(ids.as_slice(), &started.read(*at, id, budget)?) {
                let entry = &ids.as_slice()[i];
                if entry.before == 1 && !entry.duplicate { *place = entry.now; }
            }
            if place.is_none() && aligned && unchanged(*at)? { *place = Some(*at); }
        }
        places.as_mut_slice().sort_unstable_by_key(|(at, _)| *at);
        Ok(Self(places))
    }

    pub(super) fn find(&self, at: usize) -> Option<usize> {
        self.0.as_slice().binary_search_by_key(&at, |(index, _)| *index).ok().and_then(|i| self.0.as_slice()[i].1)
    }
}

// Waiting writes pass the same storage checks as edit_rows before a peer's deletion or
// a later local edit can hide one. An out-of-range setter still does nothing.
fn validate_edit(history: &History, edit: &MessageEdit, budget: &Budget) -> Result<(), StageError> {
    let valid = |text: &Text| -> Result<bool, StageError> {
        if text.as_unicode().is_some() { return Ok(true); }
        budget.work(text.len_units())?;
        Ok(char::decode_utf16(text.units()).all(|unit| unit.is_ok()))
    };
    let data = |value: &Ir| match value { Ir::Text(text) => valid(text), _ => Ok(false) };
    match edit {
        MessageEdit::SetData { index, data: value } => {
            if let Some(at) = window_at_index(*index, history.floor(), history.len() - history.floor()) {
                if !data(value)? && history.is_record(history.floor() + at, budget)? { return Err(invalid()); }
            }
        }
        MessageEdit::Append { data: value, chat_id, .. } if !data(value)? || !valid(chat_id)? => return Err(invalid()),
        _ if !follows(edit) => return Err(invalid()),
        _ => {}
    }
    Ok(())
}

/// Move the writes of each owner while preserving the position of every edit in its journal.
/// Appended rows follow the new end, including negative field indices resolved before each append.
pub(super) fn moved_history<const N: usize>(started: &HistoryRef, current: &HistoryRef, layers: [Vec<&MessageEdit>; N], budget: &Budget)
    -> Result<[Vec<Effect>; N], StageError> {
    const NOWHERE: f64 = 9_007_199_254_740_991.0;
    let mut updated = History::new(started.clone());
    for edit in layers.iter().flatten() {
        validate_edit(&updated, edit, budget)?;
        updated.apply(edit, budget)?;
    }
    let mut changes = OwnedVec::new(budget)?;
    for piece in updated.changes() {
        let Piece::Changed { origin, fields } = piece else { continue };
        let changed = |key: &'static str| -> Result<bool, StageError> {
            let Some(value) = fields.get(key.as_bytes(), budget)? else { return Ok(false) };
            Ok(!same(&started.read(origin, Projection::Field(key), budget)?, value, budget)?)
        };
        let (data, role) = (changed("data")?, changed("role")?);
        if data || role { changes.push((origin, data, role))?; }
    }
    drop(updated);
    let changes = changes.as_slice();
    let places = HistoryPlaces::new(started, current, changes.iter().map(|(at, ..)| *at), budget)?;
    let mut moved = std::array::from_fn(|_| Vec::new());
    let mut length = started.len() - started.floor();
    for (edits, moved) in layers.iter().zip(&mut moved) {
        for edit in edits {
            let place = |index: f64, data: bool| {
                let Some(i) = window_at_index(index, started.floor(), length) else { return NOWHERE };
                let at = started.floor() + i;
                if at >= started.len() { return (current.len() + (at - started.len())) as f64; }
                let Ok(i) = changes.binary_search_by_key(&at, |(at, ..)| *at) else { return NOWHERE };
                let changed = if data { changes[i].1 } else { changes[i].2 };
                if !changed { return NOWHERE; }
                places.find(at).map_or(NOWHERE, |at| at as f64)
            };
            moved.push(Effect::Message(match edit {
                MessageEdit::SetData { index, data } => MessageEdit::SetData { index: place(*index, true), data: copy_value(data, 0, budget)? },
                MessageEdit::SetRole { index, role } => MessageEdit::SetRole { index: place(*index, false), role: *role },
                MessageEdit::Append { role, data, chat_id } => {
                    length += 1;
                    MessageEdit::Append { role: *role, data: copy_value(data, 0, budget)?, chat_id: chat_id.copy(budget)? }
                }
                _ => return Err(invalid()),
            }));
        }
    }
    Ok(moved)
}

/// The next owner starts at the observed base with the earlier owner's held changes already applied.
pub(super) fn after_edits(base: &HistoryRef, edits: &[Effect], budget: &Budget) -> Result<HistoryRef, StageError> {
    let mut history = History::new(base.clone());
    for edit in message_edits(edits) { history.apply(edit, budget)?; }
    history.as_source(budget)
}

/// Observations and their rebased held writes supersede the previous set in this buffer only.
pub(super) fn replace_observed(changed: &mut Vec<Effect>, observed: HistoryRef) {
    changed.retain(|effect| !matches!(effect, Effect::ObservedHistory { .. } | Effect::Message(_)));
    changed.push(Effect::ObservedHistory { source: observed });
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::chat::MessageRole;
    use risunest_records::history::stored as source;
    use serde_json::json;

    #[test]
    fn a_refused_read_finds_nothing_new_unless_it_left_new_messages_unread() {
        use crate::persistent_store::{generation::invalid, StoreError};
        let read = |error: StoreError| {
            let store: StoreWaits = Arc::new(move |_: i64, _: Option<&WaitedMessages>, _: &[RecordFence]| Err(error.clone()));
            read_wait(&store, 1, None, &[]).map(|waited| waited.is_some())
        };
        for refused in [StoreError::CommitBusy, invalid("stale-target"), invalid("missing-conversation"), invalid("segment-skipped")] {
            assert_eq!(read(refused.clone()), Ok(false), "{refused:?}");
        }
        assert_eq!(read(invalid("history-limit")), Err(StageError::Limit("history-limit".into())));
        assert_eq!(read(invalid("unread-messages")), Err(StageError::History("history-wait".into())));
    }

    #[test]
    fn a_wait_follows_distinct_rows_and_appends_without_replaying_the_earlier_view() {
        let b = &Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let text = |s| Text::from_str(s, b).unwrap();
        let set = |index, s| MessageEdit::SetData { index, data: Ir::Text(text(s)) };
        let old = source(ir(&json!([
            {"chatId":"same","data":"A"}, {"chatId":"moved","data":"B"}, {"chatId":"same","data":"C"},
            {"chatId":"removed","data":"D"}, {"chatId":"unchanged","data":"E"}
        ]), b).unwrap(), 0);
        let fresh = source(ir(&json!([
            {"chatId":"unchanged","data":"Their E"}, {"chatId":"same","data":"C"}, {"chatId":"moved","data":"Their B","extra":true}
        ]), b).unwrap(), 0);
        let prior = Arc::downgrade(&old);
        let mut changes = Vec::new();
        replace_observed(&mut changes, old.clone());
        changes.push(Effect::Message(set(0., "Old edit")));
        let [staged, held, script] = moved_history(&old, &fresh, [
            vec![&set(2., "Ambiguous"), &set(4., "Temporary"), &set(3., "Gone")],
            vec![&set(1., "Held"), &set(-1., "E"), &MessageEdit::Append {
                role: MessageRole::User, data: Ir::Text(text("Appended")), chat_id: text("new")
            }],
            vec![&set(-1., "Script"), &MessageEdit::SetRole { index: 1., role: MessageRole::Char }]
        ], b).unwrap();
        let base = after_edits(&fresh, &staged, b).unwrap();
        replace_observed(&mut changes, base.clone());
        drop(old);
        assert!(prior.upgrade().is_none());
        let trigger = after_edits(&base, &held, b).unwrap();
        let live = after_edits(&trigger, &script, b).unwrap();
        let rows = |view: &HistoryRef| (view.floor()..view.len()).map(|i| stored(&view.read(i, Projection::Full, b).unwrap()).unwrap()).collect::<Vec<_>>();
        assert_eq!(rows(&live), vec![json!({"chatId":"unchanged","data":"Their E"}), json!({"chatId":"same","data":"C"}),
            json!({"chatId":"moved","data":"Held","extra":true,"role":"char"}), json!({"chatId":"new","role":"user","data":"Script"})]);
        assert_eq!(rows(&trigger)[3]["data"], "Appended");
        assert_eq!(rows(&after_edits(&base, &changes, b).unwrap()), rows(&fresh));
    }

    #[test]
    fn a_wait_keeps_an_unchanged_unidentified_row_only_when_visible_ids_align() {
        let b = &Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let view = |id: &str, extra: i32| source(ir(&json!([{"data":"A","extra":extra},{"chatId":id,"data":"B"}]), b).unwrap(), 7);
        let old = source(ir(&json!([{"extra":1,"data":"A"},{"chatId":"second","data":"B"}]), b).unwrap(), 7);
        let write = |index| MessageEdit::SetData { index, data: Ir::Text(Text::from_str("Changed", b).unwrap()) };
        let read = json!([{"data":"A","\u{0}partial":7},{"chatId":"second","data":"B"}]);
        assert!(is_partial(&read[0]));
        let read = source(ir(&read, b).unwrap(), 7);
        let page = |data: &str| crate::persistent_store::LuaHistorySource::resident(7, &[json!({"extra":2,"data":data}), json!({"chatId":"second","data":"B"})], b).unwrap();
        for (old, fresh, expected) in [(&old, view("second", 1), "Changed"), (&old, view("second", 2), "A"), (&old, view("other", 1), "A"),
            (&read, page("A"), "Changed"), (&read, page("Theirs"), "Theirs")] {
            let [edits] = moved_history(old, &fresh, [vec![&write(6.), &write(-2.)]], b).unwrap();
            let live = after_edits(&fresh, &edits, b).unwrap();
            assert_eq!(stored(&live.read(7, Projection::Field("data"), b).unwrap()), Some(json!(expected)));
            assert_eq!(stored(&live.read(8, Projection::Field("data"), b).unwrap()), Some(json!("B")));
        }
    }

    #[test]
    fn a_wait_rejects_unstorable_writes_even_when_the_peer_deleted_the_recipient() {
        let b = &Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let old = source(ir(&json!([null, {"chatId":"gone","data":"A"}]), b).unwrap(), 0);
        let empty = source(ir(&json!([]), b).unwrap(), 0);
        let number = |index| MessageEdit::SetData { index, data: Ir::Number(7.) };
        let invalid = || Ir::Text(Text::from_units(&[0xd800], b).unwrap());
        for edit in [number(1.), MessageEdit::SetData { index: -1., data: invalid() },
            MessageEdit::Append { role: MessageRole::User, data: invalid(), chat_id: Text::from_str("new", b).unwrap() }] {
            assert!(matches!(moved_history(&old, &empty, [vec![&edit]], b), Err(StageError::Invalid(_))));
        }
        let [ignored] = moved_history(&old, &empty, [vec![&number(0.), &number(2.)]], b).unwrap();
        assert!(after_edits(&empty, &ignored, b).unwrap().is_empty());
    }
}
