//! What other writers store while the output trigger waits, which TypeScript reads in the conversation of the page after
//! each wait.

use super::{ListenerWrites, PreparationSnapshot};
use crate::native_generation::{lua_admission::LuaRecords, preparation_effects::{saved_text, stored}, prepare,
    wait_reads::{beside_trigger, global_variables, globals, ir, rewritten, variable, FieldReads, FieldsRead, Globals, OwnEdits, OwnFields, StoreWaits}};
use crate::native_script::bound_elsewhere;
use crate::persistent_store::generation::{MessagesRead, Waited, WaitedMessages};
use risunest_ir::stage::{Effect, HostReply, LuaView, StageError};
use risunest_ir::{writes::same_name, Budget, Text, Value as Ir};
use risunest_prompt::response::{ResponseEffect, ResponseStage};
use risunest_records::root::copy;
use serde_json::{Map, Value};
use std::borrow::Cow;

pub(super) struct OutputReads<'a> {
    store: Option<&'a StoreWaits>,
    /// The `chatId` of the reply, or none for a reply without choices.
    reply: Option<&'a str>,
    revision: i64,
    /// The revision at which an `editOutput` listener read the store last. The trigger reads the messages later.
    listened: i64,
    pub(super) globals: Globals,
    fields: FieldReads,
    messages: Option<MessagesRead>,
    /// Whether the trigger reads the messages with every field.
    whole: Option<bool>,
    /// What the trigger still has to read, and its own message edits as they stand in the messages it then reads.
    changed: Vec<Effect>,
    held: Option<Vec<Effect>>,
    /// The changes that the macros of the trigger's scripts still have to read.
    unread: Vec<Effect>,
    /// The persona prompt that changed while a listener waited, and whether the chat reads another persona.
    persona: Option<Effect>,
    bound_elsewhere: bool,
}

impl<'a> OutputReads<'a> {
    pub(super) fn new(store: Option<&'a StoreWaits>, snapshot: &PreparationSnapshot, reply: Option<&'a str>, budget: &Budget) -> Result<Self, StageError> {
        let globals = globals(snapshot.root.get("globalChatVariables").cloned(), snapshot.history.conversation.get("GLGlobalVariables").cloned());
        Ok(Self { store, reply, revision: snapshot.history.revision, listened: snapshot.history.revision, globals, fields: FieldReads::new(snapshot, budget)?, messages: None, whole: None,
            changed: Vec::new(), held: None, unread: Vec::new(), persona: None,
            bound_elsewhere: bound_elsewhere(&snapshot.root, &snapshot.history.conversation) })
    }

    /// Reads the store after a wait and returns what a script reads from then on. `script` are the message edits of that
    /// script, or none when the reply has others that are not stored, and `lore` is unset once the script wrote the lorebook.
    pub(super) fn read(&mut self, stage: &ResponseStage, snapshot: &PreparationSnapshot, writes: &mut ListenerWrites, script: Option<&[Effect]>,
        lore: bool, budget: &Budget) -> Result<Vec<Effect>, StageError> {
        let Some(store) = self.store else { return Ok(Vec::new()) };
        let (pending, held) = (stage.pending_effects(), stage.held());
        let offset = snapshot.history.offset();
        let moved = self.held.take();
        let edits = script.map(|script| OwnEdits { held: moved.as_ref().map_or_else(|| held.clone(), |moved| moved.iter().collect()), script: script.iter().collect() })
            // Another list would not have the places of every edit.
            .filter(OwnEdits::follow);
        let whole = &mut self.whole;
        let wanted = edits.is_some().then(|| WaitedMessages { start: offset, known: self.messages.clone(), lua_history: snapshot.history.lua_history.clone(),
            whole: *whole.get_or_insert_with(|| prepare::names_stored_rows([&snapshot.root, &snapshot.preset, &snapshot.history.character,
                &snapshot.history.conversation])) });
        let Some(Waited { conversation_id, revision, scriptstate, globals: [shared, own], note, note_presets, records, messages }) =
            store(self.revision, wanted.as_ref(), self.fields.fences()) else {
            self.held = moved;
            return Ok(Vec::new());
        };
        self.revision = revision;
        let mut effects = Vec::new();
        let variables = match scriptstate { Some(Value::Object(variables)) => variables, _ => Map::new() };
        for (key, value) in writes.saved.observe_variables(snapshot, &variables) {
            let Some(effect) = variable(&key, value.as_ref(), budget)? else { continue };
            // The trigger reads the reply's own value until that is stored over this one.
            let own = |own: &ResponseEffect| matches!((own, &effect), (ResponseEffect::Conversation(Effect::ChatVariable { name: own, .. }),
                Effect::ChatVariable { name, .. }) if own.equals(name));
            if !pending[writes.cursor..].iter().any(own) { effects.push(effect); }
        }
        let globals = globals(shared, own);
        if self.globals != globals {
            effects.push(global_variables(&globals, budget)?);
            self.globals = globals;
        }
        effects.extend(self.take(stage, snapshot, writes, lore, &conversation_id, FieldsRead { note, presets: note_presets, records }, budget)?);
        for effect in &effects { self.changed.push(effect.copy(budget)?); }
        let mut followed = None;
        if let (Some((rows, update)), Some(edits)) = (messages, &edits) {
            if let Some((list, rows, reply)) = self.with_reply(stage, rows, budget)? {
                let started = if moved.is_some() { Cow::Borrowed(writes.saved.messages(snapshot)) } else if edits.is_empty() { Cow::Owned(Vec::new()) } else {
                    match stage.conversation().get(b"message", budget)?.and_then(stored) { Some(Value::Array(rows)) => Cow::Owned(rows), _ => Cow::Owned(Vec::new()) }
                };
                let edits = edits.over(&started, &rows, list, offset, budget)?;
                self.messages = Some(update.adopt().map_err(|_| StageError::Invalid("lua-history".into()))?);
                self.changed.extend(edits.trigger);
                effects.extend(edits.script);
                followed = Some(edits.held);
                writes.saved.rebase(rows, reply, pending.len());
            }
        }
        self.held = followed.or(moved);
        Ok(effects)
    }

    #[allow(clippy::too_many_arguments)]
    fn take(&mut self, stage: &ResponseStage, snapshot: &PreparationSnapshot, writes: &mut ListenerWrites, lore: bool, conversation_id: &str,
        read: FieldsRead, budget: &Budget) -> Result<Vec<Effect>, StageError> {
        let unsaved = stage.pending_effects()[writes.cursor..].iter()
            .filter_map(|effect| match effect { ResponseEffect::Conversation(effect) => Some(effect), _ => None });
        let mut own = OwnFields::of(stage.held().into_iter().chain(unsaved));
        own.lore |= !lore;
        let changes = self.fields.take(conversation_id, read, own, |unit| writes.saved.record(snapshot, unit), budget)?;
        if let Some([note, _]) = changes.note { writes.saved.observe_note(note); }
        for (unit, value) in changes.records { writes.saved.observe_record(unit, value); }
        Ok(changes.effects)
    }

    /// Reads the variables and fields after a wait of an `editOutput` listener, as [`Self::read`] does for the trigger.
    pub(super) fn listen(&mut self, stage: &ResponseStage, snapshot: &PreparationSnapshot, writes: &mut ListenerWrites, lore: bool, budget: &Budget)
        -> Result<Vec<Effect>, StageError> {
        let Some(waited) = self.store.and_then(|store| store(self.listened, None, self.fields.fences())) else { return Ok(Vec::new()) };
        self.listened = waited.revision;
        let variables = match waited.scriptstate { Some(Value::Object(variables)) => variables, _ => Map::new() };
        let mut effects = Vec::new();
        for (key, value) in writes.saved.observe_variables(snapshot, &variables) { effects.extend(variable(&key, value.as_ref(), budget)?); }
        effects.extend(self.take(stage, snapshot, writes, lore, &waited.conversation_id,
            FieldsRead { note: waited.note, presets: waited.note_presets, records: waited.records }, budget)?);
        for effect in &effects { self.changed.push(effect.copy(budget)?); }
        Ok(effects)
    }

    /// Reads the store once after the listeners of a stream, whose writes all come with their reply. What somebody else
    /// wrote since is the later write.
    pub(super) fn end_stream(&mut self, stage: &ResponseStage, snapshot: &PreparationSnapshot, writes: &mut ListenerWrites, reply: &mut HostReply,
        budget: &Budget) -> Result<(), StageError> {
        let HostReply::Lua(reply) = reply else { return Ok(()) };
        let lore = !OwnFields::of(&reply.effects).lore;
        let changed = self.listen(stage, snapshot, writes, lore, budget)?;
        reply.effects.retain(|own| !changed.iter().any(|stored| same_name(own, stored)));
        Ok(())
    }

    /// Hands the response and the listeners that follow what [`Self::listen`] found, before the writes of the listener.
    /// Returns whether there was any.
    pub(super) fn hear(&mut self, stage: &mut ResponseStage, records: &mut LuaRecords, budget: &Budget) -> Result<bool, StageError> {
        let changed = std::mem::take(&mut self.changed);
        for effect in &changed {
            let persona = matches!(effect, Effect::PersonaPrompt { .. });
            stage.observe_script(effect, !(persona && self.bound_elsewhere), budget)?;
            if persona { self.persona = Some(effect.copy(budget)?); }
        }
        let fields: Vec<_> = changed.iter().filter(|effect| !matches!(effect, Effect::ChatVariable { .. })).collect();
        if !fields.is_empty() { records.observe(&fields, budget)?; }
        Ok(!changed.is_empty())
    }

    /// Lets a script read the persona prompt that changed, before the writes in `view`.
    pub(super) fn show(&self, view: &mut LuaView, budget: &Budget) -> Result<(), StageError> {
        if let Some(persona) = &self.persona { view.effects.insert(0, persona.copy(budget)?); }
        Ok(())
    }

    /// The stored messages with the reply as the trigger reads it, and its place. Nothing when the reply is not among them,
    /// which the next commit of the send finds too.
    #[allow(clippy::type_complexity)]
    fn with_reply(&self, stage: &ResponseStage, rows: Vec<Value>, budget: &Budget) -> Result<Option<(Ir, Vec<Value>, Option<usize>)>, StageError> {
        let rows = Value::Array(rows);
        let mut list = ir(&rows, budget)?;
        let Value::Array(rows) = rows else { unreachable!("a message list") };
        let Some(reply) = self.reply else { return Ok(Some((list, rows, None))) };
        let mut places = rows.iter().enumerate().filter(|(_, row)| row["chatId"] == reply).map(|(at, _)| at);
        let (Some(at), None) = (places.next(), places.next()) else { return Ok(None) };
        let own = stage.output_index().zip(stage.conversation().get(b"message", budget)?.and_then(Ir::array)).and_then(|(at, rows)| rows.get(at));
        let (Some(own), Ir::Array(list_rows)) = (own, &mut list) else { return Ok(None) };
        let mut own = copy(own, budget)?;
        let text = rows[at]["data"].as_str().unwrap_or_default();
        if !matches!(own.get(b"data", budget)?, Some(Ir::Text(data)) if saved_text(data) == text) {
            own.define(Text::from_str("data", budget)?, Ir::Text(Text::from_str(text, budget)?), budget)?;
        }
        list_rows.as_mut_slice()[at] = own;
        Ok(Some((list, rows, Some(at))))
    }

    /// Hands the trigger the variables that its script stored at a wait and wrote again after it.
    pub(super) fn rewritten(&mut self, script: &[Effect], writes: &ListenerWrites, budget: &Budget) -> Result<(), StageError> {
        self.changed.extend(rewritten(script, |name| writes.saved.variable(name), budget)?);
        Ok(())
    }

    /// Hands the trigger what [`Self::read`] found. Its scripts read it too, from `records` once they are `seeded`.
    /// Returns whether the global variables changed.
    pub(super) fn apply(&mut self, stage: &mut ResponseStage, records: &mut LuaRecords, seeded: bool, budget: &Budget) -> Result<bool, StageError> {
        let changed = std::mem::take(&mut self.changed);
        self.held = None;
        for effect in &changed { stage.observe(effect, budget)?; }
        records.outdate(&changed);
        for effect in beside_trigger(&changed) {
            let whole = matches!(effect, Effect::Message(_) | Effect::GlobalVariables { .. });
            self.unread.retain(|older| !same_name(older, effect) && !(whole && std::mem::discriminant(older) == std::mem::discriminant(effect)));
            self.unread.push(effect.copy(budget)?);
        }
        let switched = changed.iter().any(|effect| matches!(effect, Effect::GlobalVariables { .. }));
        if seeded { self.seeded(records, budget)?; }
        Ok(switched)
    }

    pub(super) fn seeded(&mut self, records: &mut LuaRecords, budget: &Budget) -> Result<(), StageError> {
        if self.unread.is_empty() { return Ok(()); }
        let unread = std::mem::take(&mut self.unread);
        records.observe(&unread.iter().collect::<Vec<_>>(), budget)
    }
}
