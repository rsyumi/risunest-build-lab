//! What the start trigger stores before it waits, and what other writers store meanwhile, which TypeScript reads in the
//! conversation of the page after each wait.

use super::PreparationSnapshot;
use crate::native_generation::{lua_admission::Served, preparation_effects::{saved_text, stored}, prepare,
    wait_reads::{global_variables, globals, ir, variable, Globals, StoreWaits}};
use crate::native_script::lua_thread::{HostAnswer, HostCall};
use crate::persistent_store::{generation::{KeptVariables, MessagesRead, Waited, WaitedMessages}, script_access::ScriptVariable};
use risunest_ir::stage::{Effect, HostReply, LuaView, MessageEdit, PageCall, StageError};
use risunest_ir::{Budget, Text};
use serde_json::{Map, Value};
use std::{collections::{HashMap, HashSet}, sync::Arc};

/// Stores variables, or nothing when the store takes no commit for now. The next wait or the end of the send stores them then.
pub(in crate::native_generation) type KeepVariables = Arc<dyn Fn(&[(String, ScriptVariable)]) -> Option<KeptVariables> + Send + Sync>;

/// The store as a waiting start trigger uses it. Both calls block.
#[derive(Clone)]
pub(in crate::native_generation) struct StartStore { pub keep: KeepVariables, pub read: StoreWaits }

pub(super) struct StartWaits {
    store: StartStore,
    revision: i64,
    /// The stored `scriptstate` as the trigger reads it.
    variables: Map<String, Value>,
    globals: Globals,
    messages: Option<MessagesRead>,
    /// Whether the trigger reads the messages with every field.
    whole: Option<bool>,
    /// The writes a script handed over for its next wait.
    handed: Vec<Effect>,
    /// The last stored value of each variable the running script handed over. The script's reply repeats those writes.
    published: HashMap<String, Option<Value>>,
    /// Every variable the send wrote is in the store.
    stored: bool,
    /// The fields of `variables` that the trigger still has to read, and whether it has to read `globals`.
    unread: Vec<String>,
    unread_globals: bool,
    rows: Option<Vec<Value>>,
    /// The snapshot has older variables than `variables`, and the records of the scripts have.
    moved: bool,
    outdated: bool,
}

fn assignment(effect: &Effect) -> Option<(String, Option<Value>)> {
    match effect { Effect::ChatVariable { name, value } => Some((format!("${}", saved_text(name)), stored(value))), _ => None }
}

impl StartWaits {
    pub(super) fn new(store: StartStore, snapshot: &PreparationSnapshot) -> Self {
        let conversation = &snapshot.history.conversation;
        Self { store, revision: snapshot.history.revision, variables: conversation["scriptstate"].as_object().cloned().unwrap_or_default(),
            globals: globals(snapshot.root.get("globalChatVariables").cloned(), conversation.get("GLGlobalVariables").cloned()),
            messages: None, whole: None, handed: Vec::new(), published: HashMap::new(), stored: false, unread: Vec::new(), unread_globals: false,
            rows: None, moved: false, outdated: false }
    }

    /// Stores the variables among `effects`. Returns whether the store holds them.
    pub(super) fn keep(&mut self, effects: &[Effect]) -> bool {
        let (mut variables, mut places) = (Vec::<(String, ScriptVariable)>::new(), HashMap::new());
        for (key, value) in effects.iter().filter_map(assignment) {
            let value = value.map_or(ScriptVariable::Undefined, ScriptVariable::Value);
            let name = key[1..].to_owned();
            match places.get(&key) {
                Some(&at) => variables[at] = (name, value),
                None => { places.insert(key, variables.len()); variables.push((name, value)); }
            }
        }
        if variables.is_empty() { return false; }
        let Some(kept) = (self.store.keep)(&variables) else { return false };
        // Another commit in between is still to be read.
        if kept.before == self.revision { self.revision = kept.after; }
        for (name, value) in variables {
            match value {
                ScriptVariable::Value(value) => { self.variables.insert(format!("${name}"), value); }
                ScriptVariable::Undefined => { self.variables.shift_remove(&format!("${name}")); }
            }
        }
        (self.stored, self.moved) = (true, true);
        true
    }

    /// The messages the next read takes over. None once the send has message edits of its own, whose places another list
    /// would not have.
    pub(super) fn wanted(&mut self, snapshot: &PreparationSnapshot, messages: bool) -> Option<WaitedMessages> {
        let whole = &mut self.whole;
        messages.then(|| WaitedMessages { start: snapshot.history.offset(), known: self.messages.clone(),
            whole: *whole.get_or_insert_with(|| prepare::names_stored_rows([&snapshot.root, &snapshot.preset, &snapshot.history.character,
                &snapshot.history.conversation])) })
    }

    /// Reads the store after a wait and returns what changed.
    pub(super) fn read(&mut self, wanted: Option<WaitedMessages>, budget: &Budget) -> Result<Vec<Effect>, StageError> {
        let Some(Waited { revision, scriptstate, globals: [shared, own], messages }) = (self.store.read)(self.revision, wanted.as_ref()) else {
            return Ok(Vec::new());
        };
        self.revision = revision;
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
        if let Some((rows, read)) = messages {
            let rows = Value::Array(rows);
            effects.push(Effect::Message(MessageEdit::Replace { messages: ir(&rows, budget)? }));
            let Value::Array(rows) = rows else { unreachable!("a message list") };
            (self.messages, self.rows) = (Some(read), Some(rows));
        }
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
        if let Some(rows) = self.rows.take() {
            let rows = Value::Array(rows);
            changed.push(Effect::Message(MessageEdit::Replace { messages: ir(&rows, budget)? }));
            let Value::Array(rows) = rows else { unreachable!("a message list") };
            snapshot.history.messages = rows;
        }
        if std::mem::take(&mut self.moved) {
            snapshot.history.conversation["scriptstate"] = Value::Object(self.variables.clone());
            self.outdated = true;
        }
        Ok((std::mem::take(&mut self.stored), changed))
    }

    /// Takes what the trigger wrote before it calls a script. The script's first wait stores it.
    pub(super) fn call(&mut self, variables: Vec<Effect>) { self.handed = variables; }

    /// Lets a script read the stored variables, which its records can be older than, before the writes in `view`.
    pub(super) fn show(&self, view: &mut LuaView, budget: &Budget) -> Result<(), StageError> {
        if !self.outdated { return Ok(()); }
        let value = ir(&Value::Object(self.variables.clone()), budget)?;
        view.effects.insert(0, Effect::ChatField { field: Text::from_str("scriptstate", budget)?, value });
        Ok(())
    }

    /// Stores what a script hands over before it waits, and reads the store for it afterwards. `answer` takes every other
    /// call.
    pub(super) fn serve<'a>(&mut self, call: HostCall, unedited: bool, snapshot: &PreparationSnapshot, budget: &Budget,
        answer: impl FnOnce(HostCall) -> Served<'a>) -> Served<'a> {
        let call = match call {
            HostCall::Reread { messages } => {
                let wanted = self.wanted(snapshot, unedited && messages);
                return match self.read(wanted, budget) {
                    Ok(effects) => Served::Now(HostAnswer::Stored(effects)),
                    Err(error) => Served::Failed(error),
                };
            }
            HostCall::OutputWait(inner, effects) => {
                self.handed.extend(effects);
                inner.map(|call| *call)
            }
            call => Some(call),
        };
        if !matches!(call, Some(HostCall::Page(PageCall::Normal(_) | PageCall::Error(_)) | HostCall::Tokens(_) | HostCall::Redraw(_))) {
            let handed = std::mem::take(&mut self.handed);
            if self.keep(&handed) { self.published.extend(handed.iter().filter_map(assignment)); } else { self.handed = handed; }
        }
        match call { Some(call) => answer(call), None => Served::Now(HostAnswer::Elapsed) }
    }

    /// Leaves in the reply of a script what the store does not hold yet. The trigger reads the rest as stored.
    pub(super) fn finish(&mut self, reply: &mut HostReply) {
        self.handed.clear();
        let published = std::mem::take(&mut self.published);
        let HostReply::Lua(reply) = reply else { return };
        let last: HashMap<_, _> = reply.effects.iter().filter_map(assignment).collect();
        let held: HashSet<_> = published.into_iter().filter(|(key, value)| last.get(key) == Some(value)).map(|(key, _)| key).collect();
        reply.effects.retain(|effect| !assignment(effect).is_some_and(|(key, _)| held.contains(&key)));
        self.unread.extend(held);
    }
}
