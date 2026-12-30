//! What other writers stored while a run waited, as the changes the run reads from then on.

use super::inputs::PreparationSnapshot;
use super::preparation_effects::{edit_rows, saved_text, selected_persona_id, stored, RecordUnit, CHARACTER_RECORD_FIELDS};
use crate::persistent_store::{generation::{Waited, WaitedMessages}, script_access::UnitFence};
use crate::native_script::cloned_field;
use risunest_ir::{chat::copy_value, json::parse_json, stage::{Effect, MessageEdit, StageError}, Budget, OwnedVec, Text, Value as Ir};
use risunest_records::edits::window_at_index;
use serde_json::{Map, Value};
use std::{borrow::Cow, collections::HashMap, sync::Arc};

/// Reads the store past a revision, with the records that are not those of the fences. It finds nothing while the store is
/// closed, which the next wait tries again.
pub(super) type StoreWaits = Arc<dyn Fn(i64, Option<&WaitedMessages>, &[RecordFence]) -> Option<Waited> + Send + Sync>;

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

/// How they go on over the messages another writer left, `rows`, which the trigger reads as `list`.
pub(super) struct FollowedEdits { pub trigger: Vec<Effect>, pub held: Vec<Effect>, pub script: Vec<Effect> }

impl OwnEdits<'_> {
    pub(super) fn is_empty(&self) -> bool { message_edits(self.held.iter().chain(&self.script).copied()).next().is_none() }

    /// Whether another list keeps the places of the edits.
    pub(super) fn follow(&self) -> bool { message_edits(self.held.iter().chain(&self.script).copied()).all(follows) }

    pub(super) fn over(&self, started: &[Value], rows: &[Value], list: Ir, offset: usize, budget: &Budget) -> Result<FollowedEdits, StageError> {
        let layers = [message_edits(self.held.iter().copied()).collect(), message_edits(self.script.iter().copied()).collect()];
        let [held, edits] = moved(started, rows, offset, layers, budget)?;
        let mut trigger = vec![Effect::Message(MessageEdit::Replace { messages: copy_value(&list, 0, budget)? })];
        let mut conversation = Ir::Object(OwnedVec::new(budget)?);
        conversation.define(Text::from_str("message", budget)?, list, budget)?;
        for effect in &held {
            risunest_records::edits::apply_window_conversation_effect(&mut conversation, offset, effect, budget)?;
            trigger.push(effect.copy(budget)?);
        }
        let list = copy_value(conversation.get(b"message", budget)?.ok_or_else(invalid)?, 0, budget)?;
        let mut script = vec![Effect::Message(MessageEdit::Replace { messages: list })];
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
