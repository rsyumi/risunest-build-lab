//! What the start trigger stores before it waits, and what other writers store meanwhile, which TypeScript reads in the
//! conversation of the page after each wait.

use super::PreparationSnapshot;
use crate::native_generation::{lua_admission::Served, preparation_effects::{read_record, saved_text, selected_persona_id, stored, PreparedRecord, RecordUnit}, prepare,
    wait_reads::{global_variables, globals, ir, put_note, put_record, read_wait, replace_observed, variable, FieldReads, FieldsRead, Globals, OwnEdits, OwnFields, StoreWaits,
        StoredNote}};
use crate::native_script::cloned_field;
use crate::native_script::lua_thread::{HostAnswer, HostCall};
use crate::persistent_store::{generation::{KeptWrites, MessagesRead, Waited, WaitedMessages}, script_access::ScriptVariable};
use risunest_ir::stage::{Effect, HostReply, LuaView, PageCall, StageError};
use risunest_ir::{Budget, Text};
use risunest_prompt::machine::TriggerWait;
use serde_json::{Map, Value};
use std::{collections::HashMap, sync::Arc};

/// Stores variables and records, or nothing when the store takes no commit for now. The next wait or the end of the send
/// stores them then.
pub(in crate::native_generation) type KeepWrites = Arc<dyn Fn(&[(String, ScriptVariable)], &[PreparedRecord]) -> Option<KeptWrites> + Send + Sync>;

/// The store as a waiting start trigger uses it. Both calls block.
#[derive(Clone)]
pub(in crate::native_generation) struct StartStore { pub keep: KeepWrites, pub read: StoreWaits }

pub(super) struct StartWaits {
    store: StartStore,
    revision: i64,
    /// The stored `scriptstate` as the trigger reads it.
    variables: Map<String, Value>,
    globals: Globals,
    fields: FieldReads,
    messages: Option<MessagesRead>,
    /// Whether the trigger reads the messages with every field.
    whole: Option<bool>,
    /// The writes a script handed over for its next wait.
    handed: Vec<Effect>,
    /// The script is a listener of the request, which reads the stored character. A trigger has its own copy.
    listener: bool,
    /// The last stored value of each variable the running script handed over. The script's reply repeats those writes.
    published: HashMap<String, Option<Value>>,
    /// Every variable the send wrote is in the store.
    stored: bool,
    /// The fields of `variables` that the trigger still has to read, and whether it has to read `globals`.
    unread: Vec<String>,
    unread_globals: bool,
    /// The message edits the trigger holds, or none when no other message list can take them.
    edits: Option<Vec<Effect>>,
    /// The fields the send wrote itself.
    own: OwnFields,
    /// The other changes that the trigger still has to read, and what the snapshot then takes over.
    changed: Vec<Effect>,
    note: Option<StoredNote>,
    records: Vec<(RecordUnit, Option<Value>)>,
    rows: Option<crate::native_generation::operation::StoredHistory>,
    /// The changes of the character that the scripts of the trigger do not read in their macros, and later ones do.
    late: Vec<Effect>,
    /// The persona prompt another writer stored.
    persona: Option<Effect>,
    /// The snapshot has older variables than `variables`, and the records of the scripts have.
    moved: bool,
    outdated: bool,
}

fn assignment(effect: &Effect) -> Option<(String, Option<Value>)> {
    match effect { Effect::ChatVariable { name, value } => Some((format!("${}", saved_text(name)), stored(value))), _ => None }
}

/// The field of the character or persona that `effect` writes. The note and the lorebook of the chat stay with the trigger.
fn record(effect: &Effect, persona: Option<&str>) -> Option<(RecordUnit, Option<Value>)> {
    match effect {
        Effect::CharacterField { field, value } => Some((RecordUnit::of(field.as_unicode()?, None)?, Some(Value::String(saved_text(value))))),
        Effect::CharacterValue { field, value } => Some((RecordUnit::of(field.as_unicode()?, None)?, stored(value))),
        Effect::PersonaPrompt { value } => Some((RecordUnit::of("personaPrompt", persona)?, stored(value))),
        _ => None,
    }
}

/// The value of a record as the send last read or stored it.
fn known(records: &[(RecordUnit, Option<Value>)], unit: &RecordUnit, snapshot: &PreparationSnapshot) -> Option<Value> {
    records.iter().rev().find(|(saved, _)| saved == unit).map_or_else(|| read_record(snapshot, unit).cloned(), |(_, value)| value.clone())
}

impl StartWaits {
    pub(super) fn new(store: StartStore, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Self, StageError> {
        let conversation = &snapshot.history.conversation;
        Ok(Self { store, fields: FieldReads::new(snapshot, budget)?, revision: snapshot.history.revision, variables: conversation["scriptstate"].as_object().cloned().unwrap_or_default(),
            globals: globals(snapshot.root.get("globalChatVariables").cloned(), conversation.get("GLGlobalVariables").cloned()),
            messages: None, whole: None, handed: Vec::new(), listener: false, published: HashMap::new(), stored: false, unread: Vec::new(), unread_globals: false,
            edits: None, own: OwnFields::default(), changed: Vec::new(), note: None, records: Vec::new(), rows: None, late: Vec::new(),
            persona: None, moved: false, outdated: false })
    }

    /// Takes over how the trigger waits.
    pub(super) fn begin(&mut self, wait: TriggerWait) { (self.edits, self.own) = (wait.edits, OwnFields { note: wait.note, lore: wait.lore }); }

    /// Stores the variables and records among `effects`. Returns whether the store holds them.
    pub(super) fn keep(&mut self, effects: &[Effect], snapshot: &PreparationSnapshot) -> bool {
        let (mut variables, mut places) = (Vec::<(String, ScriptVariable)>::new(), HashMap::new());
        for (key, value) in effects.iter().filter_map(assignment) {
            let value = value.map_or(ScriptVariable::Undefined, ScriptVariable::Value);
            let name = key[1..].to_owned();
            match places.get(&key) {
                Some(&at) => variables[at] = (name, value),
                None => { places.insert(key, variables.len()); variables.push((name, value)); }
            }
        }
        let persona = selected_persona_id(&snapshot.root, &snapshot.history.conversation);
        let mut records = Vec::<PreparedRecord>::new();
        for (unit, value) in effects.iter().filter_map(|effect| record(effect, persona)) {
            match records.iter_mut().find(|record| record.unit == unit) {
                Some(record) => record.value = value,
                None => { let original = known(&self.records, &unit, snapshot); records.push(PreparedRecord { unit, value, original }); }
            }
        }
        records.retain(|record| record.value != record.original);
        if variables.is_empty() && records.is_empty() { return false; }
        let Some(kept) = (self.store.keep)(&variables, &records) else { return false };
        // Another commit in between is still to be read.
        if kept.before == self.revision { self.revision = kept.after; }
        self.records.extend(records.into_iter().map(|record| (record.unit, record.value)));
        if variables.is_empty() { return true; }
        for (name, value) in variables {
            match value {
                ScriptVariable::Value(value) => { self.variables.insert(format!("${name}"), value); }
                ScriptVariable::Undefined => { self.variables.shift_remove(&format!("${name}")); }
            }
        }
        (self.stored, self.moved) = (true, true);
        true
    }

    /// Reads the store after a wait and returns what a script reads from then on. `script` are the message edits of that
    /// script, and `lore` is unset once it wrote the lorebook.
    pub(super) fn read(&mut self, script: &[Effect], lore: bool, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Vec<Effect>, StageError> {
        let started = self.rows.as_ref().unwrap_or(&snapshot.history);
        let edits = self.edits.as_ref().map(|held| OwnEdits { held: held.iter().collect(), script: script.iter().collect() });
        let whole = &mut self.whole;
        let wanted = match &edits {
            Some(edits) if edits.follow() => Some(WaitedMessages::follow(started,
                *whole.get_or_insert_with(|| prepare::names_stored_rows([&snapshot.root, &snapshot.preset, &snapshot.history.character,
                    &snapshot.history.conversation])), self.messages.clone(), None)),
            // Another list would not have the places of every edit.
            Some(_) => None,
            // The trigger has ended, and a listener waits.
            None => Some(WaitedMessages::none()),
        };
        let Some(Waited { conversation_id, revision, scriptstate, globals: [shared, own], note, note_presets, records, messages }) =
            read_wait(&self.store.read, self.revision, wanted.as_ref(), self.fields.fences(), budget)? else { return Ok(Vec::new()) };
        let followed = if let (Some((read, history, _)), Some(edits)) = (messages, edits) {
            let source = history.required_source(budget)?;
            let before = if edits.is_empty() { source.clone() } else if let Some(started) = started.source(budget)? { started } else {
                // A complete chat has no source, even when it was read without the fields that no stage reads.
                risunest_records::history::stored(ir(&Value::Array(started.messages.clone()), budget)?, started.offset())
            };
            let edits = edits.over(&before, &source, budget)?;
            Some((read, history, source, edits))
        } else { None };
        let variables = match scriptstate { Some(Value::Object(variables)) => variables, _ => Map::new() };
        let gone = self.variables.keys().filter(|key| !variables.contains_key(*key));
        let written = variables.iter().filter(|(key, value)| self.variables.get(*key) != Some(value)).map(|(key, _)| key);
        let changed: Vec<_> = gone.chain(written).cloned().collect();
        self.moved |= !changed.is_empty();
        let mut effects = Vec::new();
        for key in changed {
            let Some(effect) = variable(&key, variables.get(&key), budget)? else { continue };
            effects.push(effect);
            // The reply of a script that wrote the name before this gives it a new value.
            self.published.remove(&key);
            self.unread.push(key);
        }
        self.variables = variables;
        let globals = globals(shared, own);
        if self.globals != globals {
            effects.push(global_variables(&globals, budget)?);
            (self.globals, self.unread_globals) = (globals, true);
        }
        let own = OwnFields { lore: self.own.lore || !lore, ..self.own };
        let changes = self.fields.take(&conversation_id, FieldsRead { note, presets: note_presets, records }, own,
            |unit| known(&self.records, unit, snapshot), budget)?;
        for effect in &changes.effects { self.changed.push(effect.copy(budget)?); }
        effects.extend(changes.effects);
        self.records.extend(changes.records);
        self.note = changes.note.or(self.note.take());
        if let Some((read, history, source, edits)) = followed {
            replace_observed(&mut self.changed, source);
            self.changed.extend(edits.trigger);
            effects.extend(edits.script);
            (self.messages, self.rows, self.edits) = (Some(read), Some(history), Some(edits.held));
        }
        self.revision = revision;
        Ok(effects)
    }

    /// Moves the snapshot to what the store holds. Returns whether it holds every variable the send wrote, and what the
    /// trigger has to read of it.
    pub(super) fn settle(&mut self, snapshot: &mut PreparationSnapshot, budget: &Budget) -> Result<(bool, Vec<Effect>), StageError> {
        let mut changed = Vec::new();
        for key in std::mem::take(&mut self.unread) { changed.extend(variable(&key, self.variables.get(&key), budget)?); }
        if std::mem::take(&mut self.unread_globals) {
            changed.push(global_variables(&self.globals, budget)?);
            let [shared, own] = self.globals.clone();
            (snapshot.root["globalChatVariables"], snapshot.history.conversation["GLGlobalVariables"]) = (shared, own);
        }
        if let Some(note) = self.note.take() { put_note(snapshot, note); }
        for (unit, value) in std::mem::take(&mut self.records) { put_record(snapshot, &unit, value); }
        if let Some(history) = self.rows.take() {
            let old = &mut snapshot.history;
            old.messages = history.messages;
            old.lua_history = history.lua_history;
            old.window = history.window;
            old.revision = history.revision;
            snapshot.hypa_v3_window = None;
        }
        for effect in std::mem::take(&mut self.changed) {
            match &effect {
                Effect::CharacterValue { field, .. } if cloned_field(field) => self.late.push(effect.copy(budget)?),
                Effect::PersonaPrompt { .. } => self.persona = Some(effect.copy(budget)?),
                _ => {}
            }
            changed.push(effect);
        }
        (self.edits, self.own) = (None, OwnFields::default());
        if std::mem::take(&mut self.moved) {
            snapshot.history.conversation["scriptstate"] = Value::Object(self.variables.clone());
            self.outdated = true;
        }
        Ok((std::mem::take(&mut self.stored), changed))
    }

    /// What the macros of the scripts after the trigger read from then on.
    pub(super) fn late(&mut self) -> Vec<Effect> { std::mem::take(&mut self.late) }

    /// Takes what the send wrote before it calls a script. The script's first wait stores it.
    pub(super) fn call(&mut self, writes: Vec<Effect>, listener: bool) { (self.handed, self.listener) = (writes, listener); }

    /// Lets a script read the stored variables and persona, which its records can be older than, before the writes in `view`.
    pub(super) fn show(&self, view: &mut LuaView, budget: &Budget) -> Result<(), StageError> {
        if let Some(persona) = &self.persona { view.effects.insert(0, persona.copy(budget)?); }
        if !self.outdated { return Ok(()); }
        let value = ir(&Value::Object(self.variables.clone()), budget)?;
        view.effects.insert(0, Effect::ChatField { field: Text::from_str("scriptstate", budget)?, value });
        Ok(())
    }

    /// Stores what a script hands over before it waits, and reads the store for it afterwards. `answer` takes every other
    /// call.
    pub(super) fn serve<'a>(&mut self, call: HostCall, snapshot: &PreparationSnapshot, budget: &Budget,
        answer: impl FnOnce(HostCall) -> Served<'a>) -> Served<'a> {
        let call = match call {
            HostCall::Reread { edits, lore } => return match self.read(&edits, lore, snapshot, budget) {
                Ok(effects) => Served::Now(HostAnswer::Stored { effects, cloned: !self.listener }),
                Err(error) => Served::Failed(error),
            },
            HostCall::OutputWait(inner, effects) => {
                self.handed.extend(effects);
                inner.map(|call| *call)
            }
            call => Some(call),
        };
        if !matches!(call, Some(HostCall::Page(PageCall::Normal(_) | PageCall::Error(_)) | HostCall::Tokens(_) | HostCall::Redraw(_))) {
            let handed = std::mem::take(&mut self.handed);
            if self.keep(&handed, snapshot) { self.published.extend(handed.iter().filter_map(assignment)); } else { self.handed = handed; }
        }
        match call { Some(call) => answer(call), None => Served::Now(HostAnswer::Elapsed) }
    }

    /// Leaves in the reply of a script what the store does not hold yet. The trigger first reads what the store holds of the
    /// variables that the script stored, since it drops a write of the value it has.
    pub(super) fn finish(&mut self, reply: &mut HostReply) {
        self.handed.clear();
        let published = std::mem::take(&mut self.published);
        let HostReply::Lua(reply) = reply else { return };
        let last: HashMap<_, _> = reply.effects.iter().filter_map(assignment).collect();
        reply.effects.retain(|effect| !assignment(effect).is_some_and(|(key, _)| published.get(&key).is_some_and(|value| last.get(&key) == Some(value))));
        self.unread.extend(published.into_keys());
    }
}
