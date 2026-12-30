//! What other writers stored while a run waited, as the changes the run reads from then on.

use super::inputs::PreparationSnapshot;
use super::preparation_effects::{edit_rows, saved_text, selected_persona_id, stored, RecordUnit, CHARACTER_RECORD_FIELDS};
use crate::persistent_store::{generation::{Waited, WaitedMessages}, script_access::UnitFence};
use crate::native_script::cloned_field;
use risunest_ir::{chat::copy_value, json::parse_json, stage::{Effect, MessageEdit, StageError}, Budget, OwnedVec, Text, Value as Ir};
use risunest_ir::history::{HistoryRef, HistorySource, Projection};
use risunest_records::{edits::window_at_index, history::{History, Piece}};
use serde_json::{Map, Value};
use std::{borrow::Cow, collections::HashMap, sync::Arc};

pub(super) type StoreWaits = Arc<dyn Fn(i64, Option<&WaitedMessages>, &[RecordFence]) -> crate::persistent_store::StoreResult<Option<Waited>> + Send + Sync>;

/// Read on the same bounded writer retry interval as a send. A projection error must not
/// masquerade as an unchanged revision while a Lua call is suspended.
pub(super) fn read_wait(store: &StoreWaits, seen: i64, messages: Option<&WaitedMessages>, fences: &[RecordFence], budget: &Budget)
    -> Result<Option<Waited>, StageError> {
    let started = std::time::Instant::now();
    loop {
        budget.check()?;
        match store(seen, messages, fences) {
            Ok(waited) => return Ok(waited),
            Err(error) if super::interaction::passes(&error) && started.elapsed() < super::owner::WRITER_LOOK => {
                std::thread::sleep(super::owner::WRITER_PAUSE);
            }
            Err(error) if crate::persistent_store::generation::past_history_limit(&error) => return Err(StageError::Limit("history-limit".into())),
            Err(_) => return Err(StageError::Invalid("history-wait".into())),
        }
    }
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

/// Where the messages of `started` stand in `current`.
pub(super) struct Places<'a> {
    started: &'a [Value],
    current: &'a [Value],
    /// The place of each ID, or none for one that several messages have.
    before: HashMap<&'a str, Option<usize>>,
    pub now: HashMap<&'a str, Option<usize>>,
    /// Both lists have the same IDs in the same order.
    aligned: bool,
}

impl<'a> Places<'a> {
    pub(super) fn new(started: &'a [Value], current: &'a [Value]) -> Self {
        fn ids(rows: &[Value]) -> HashMap<&str, Option<usize>> {
            let mut ids = HashMap::new();
            for (at, row) in rows.iter().enumerate() {
                if let Some(id) = row["chatId"].as_str().filter(|id| !id.is_empty()) {
                    ids.entry(id).and_modify(|at| *at = None).or_insert(Some(at));
                }
            }
            ids
        }
        let aligned = started.len() == current.len() && started.iter().zip(current).all(|(left, right)| left.get("chatId") == right.get("chatId"));
        Self { started, current, before: ids(started), now: ids(current), aligned }
    }

    pub(super) fn find(&self, at: usize) -> Option<usize> {
        let base = &self.started[at];
        let found = match base["chatId"].as_str().filter(|id| self.before.get(*id).copied().flatten().is_some()) {
            Some(id) => *self.now.get(id)?,
            None => None,
        };
        // Without an ID of its own, a message is known by its place in an otherwise unchanged list.
        found.or_else(|| (self.aligned && self.current[at] == *base).then_some(at))
    }
}

pub(super) fn message_edits<'a>(effects: impl IntoIterator<Item = &'a Effect>) -> impl Iterator<Item = &'a MessageEdit> {
    effects.into_iter().filter_map(|effect| match effect { Effect::Message(edit) => Some(edit), _ => None })
}

/// Whether the edit goes on standing for its message when another writer changes the list. TypeScript keeps the list of a
/// run that removed, moved, inserted or replaced messages as it was, and refuses its edits then.
pub(super) fn follows(edit: &MessageEdit) -> bool {
    matches!(edit, MessageEdit::SetData { .. } | MessageEdit::SetRole { .. } | MessageEdit::Append { .. })
}

/// Edits that follow, made over `started` one of `layers` after the other, where they stand in `current`: a field edit on
/// its message, the new messages after the last one. An edit whose message is gone, or that left the field as it was,
/// finds no message from then on. The first row of both lists is the message `offset` of the conversation.
pub(super) fn moved<const N: usize>(started: &[Value], current: &[Value], offset: usize, layers: [Vec<&MessageEdit>; N], budget: &Budget)
    -> Result<[Vec<Effect>; N], StageError> {
    const NOWHERE: f64 = 9_007_199_254_740_991.0;
    if layers.iter().all(Vec::is_empty) { return Ok(std::array::from_fn(|_| Vec::new())); }
    let mut result = started.to_vec();
    for edit in layers.iter().flatten() { edit_rows(&mut result, offset, edit).map_err(|_| invalid())?; }
    let (places, mut length) = (Places::new(started, current), started.len());
    let mut moved = std::array::from_fn(|_| Vec::new());
    for (edits, moved) in layers.iter().zip(&mut moved) {
        for edit in edits {
            let place = |index: f64, field: &str| match window_at_index(index, offset, length) {
                Some(at) if at >= started.len() => (offset + at - started.len() + current.len()) as f64,
                Some(at) if started[at].get(field) != result[at].get(field) => places.find(at).map_or(NOWHERE, |at| (offset + at) as f64),
                _ => NOWHERE,
            };
            moved.push(Effect::Message(match edit {
                MessageEdit::SetData { index, data } => MessageEdit::SetData { index: place(*index, "data"), data: copy_value(data, 0, budget)? },
                MessageEdit::SetRole { index, role } => MessageEdit::SetRole { index: place(*index, "role"), role: *role },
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

pub(super) fn message_list(rows: &[Value], budget: &Budget) -> Result<Effect, StageError> {
    Ok(Effect::Message(MessageEdit::Replace { messages: ir(&Value::Array(rows.to_vec()), budget)? }))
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
        for (at, place) in places.as_mut_slice() {
            if let Some(i) = hit(ids.as_slice(), &started.read(*at, id, budget)?) {
                let entry = &ids.as_slice()[i];
                if entry.before == 1 && !entry.duplicate { *place = entry.now; }
            }
            if place.is_none() && aligned && same(&started.read(*at, Projection::Full, budget)?,
                &current.read(*at, Projection::Full, budget)?, budget)? {
                *place = Some(*at);
            }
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
        for (fresh, expected) in [(view("second", 1), "Changed"), (view("second", 2), "A"), (view("other", 1), "A")] {
            let [edits] = moved_history(&old, &fresh, [vec![&write(6.), &write(-2.)]], b).unwrap();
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
