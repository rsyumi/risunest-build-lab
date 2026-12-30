//! What other writers store while the output trigger waits, which TypeScript reads in the conversation of the page after
//! each wait.

use super::{ListenerWrites, PreparationSnapshot};
use crate::native_generation::{lua_admission::LuaRecords, preparation_effects::saved_text, prepare,
    wait_reads::{beside_trigger, global_variables, globals, read_wait, replace_observed, rewritten, variable, FieldReads, FieldsRead,
        Globals, OwnEdits, OwnFields, StoreWaits}};
use crate::native_script::bound_elsewhere;
use crate::persistent_store::generation::{MessagesRead, Waited, WaitedMessages};
use risunest_ir::history::{HistoryMask, HistoryRef, HistorySource, Projection};
use risunest_ir::stage::{Effect, HostReply, LuaView, StageError};
use risunest_ir::{writes::same_name, Budget, OwnedVec, Text, Value as Ir};
use risunest_prompt::response::{ResponseEffect, ResponseStage};
use risunest_records::root::copy;
use serde_json::{Map, Value};
use std::sync::Arc;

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
    pending: Option<(HistoryRef, Option<usize>)>,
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
            changed: Vec::new(), held: None, pending: None, unread: Vec::new(), persona: None,
            bound_elsewhere: bound_elsewhere(&snapshot.root, &snapshot.history.conversation) })
    }

    /// Reads the store after a wait and returns what a script reads from then on. `script` are the message edits of that
    /// script, or none when the reply has others that are not stored, and `lore` is unset once the script wrote the lorebook.
    pub(super) fn read(&mut self, stage: &ResponseStage, snapshot: &PreparationSnapshot, writes: &mut ListenerWrites, script: Option<&[Effect]>,
        lore: bool, budget: &Budget) -> Result<Vec<Effect>, StageError> {
        let Some(store) = self.store else { return Ok(Vec::new()) };
        let (pending, held) = (stage.pending_effects(), stage.held());
        let edits = script.map(|script| OwnEdits { held: self.held.as_ref().map_or(held, |moved| moved.iter().collect()), script: script.iter().collect() })
            // Another list would not have the places of every edit.
            .filter(OwnEdits::follow);
        let whole = &mut self.whole;
        let wanted = edits.is_some().then(|| WaitedMessages::follow(&snapshot.history,
            *whole.get_or_insert_with(|| prepare::names_stored_rows([&snapshot.root, &snapshot.preset, &snapshot.history.character,
                &snapshot.history.conversation])), self.messages.clone(), self.reply));
        let Some(Waited { conversation_id, revision, scriptstate, globals: [shared, own], note, note_presets, records, messages }) =
            read_wait(store, self.revision, wanted.as_ref(), self.fields.fences(), budget)? else { return Ok(Vec::new()) };
        let followed = if let (Some((read, history, reply)), Some(edits)) = (messages, edits) {
            let stored = history.required_source(budget)?;
            let (before, position) = if let Some((base, at)) = &self.pending {
                (base.clone(), *at)
            } else if reply.is_none() && edits.is_empty() {
                (stored.clone(), None)
            } else {
                let source = match stage.history(budget)? {
                    Some(source) => source,
                    None => {
                        let list = stage.conversation().get(b"message", budget)?.ok_or_else(history_error)?;
                        risunest_records::history::stored(copy(list, budget)?, snapshot.history.visibility_floor())
                    }
                };
                (source, stage.output_position())
            };
            let source = match reply {
                Some(at) => ReplyView::view(&before, position.ok_or_else(history_error)?, &stored, at, budget)?,
                None => stored.clone(),
            };
            let edits = edits.over(&before, &source, budget)?;
            Some((read, stored, source, reply, edits))
        } else { None };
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
        if let Some((read, stored, source, reply, edits)) = followed {
            writes.saved.rebase_history(stored, reply, pending.len(), budget)?;
            replace_observed(&mut self.changed, source.clone());
            self.changed.extend(edits.trigger);
            effects.extend(edits.script);
            self.pending = Some((source, reply));
            self.messages = Some(read);
            self.held = Some(edits.held);
        }
        self.revision = revision;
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
        let Some(store) = self.store else { return Ok(Vec::new()) };
        let Some(waited) = read_wait(store, self.listened, None, self.fields.fences(), budget)? else { return Ok(Vec::new()) };
        let variables = match waited.scriptstate { Some(Value::Object(variables)) => variables, _ => Map::new() };
        let mut effects = Vec::new();
        for (key, value) in writes.saved.observe_variables(snapshot, &variables) { effects.extend(variable(&key, value.as_ref(), budget)?); }
        effects.extend(self.take(stage, snapshot, writes, lore, &waited.conversation_id,
            FieldsRead { note: waited.note, presets: waited.note_presets, records: waited.records }, budget)?);
        for effect in &effects { self.changed.push(effect.copy(budget)?); }
        self.listened = waited.revision;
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
        let position = self.pending.take().and_then(|(_, at)| at);
        for effect in &changed {
            stage.observe(effect, budget)?;
            if let (Effect::ObservedHistory { .. }, Some(at)) = (effect, position) { stage.relocate_output(at)?; }
        }
        records.outdate(&changed);
        for effect in beside_trigger(&changed) {
            if let Effect::ObservedHistory { source } = effect {
                replace_observed(&mut self.unread, source.clone());
                continue;
            }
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

fn history_error() -> StageError { StageError::Invalid("history-reply".into()) }

/// The trigger owns the reply it has parsed. A wait refreshes its stored text and position.
/// Persistence still compares to the actual stored source, without this override.
struct ReplyView {
    stored: HistoryRef,
    position: usize,
    own: HistoryRef,
}

impl std::fmt::Debug for ReplyView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("ReplyView").finish_non_exhaustive() }
}

impl ReplyView {
    fn view(before: &HistoryRef, previous: usize, stored: &HistoryRef, position: usize, budget: &Budget) -> Result<HistoryRef, StageError> {
        let mut row = before.read(previous, Projection::Full, budget)?;
        let data = match stored.read(position, Projection::Field("data"), budget)? {
            Ir::Text(data) => data,
            _ => Text::from_str("", budget)?,
        };
        if !matches!(row.get(b"data", budget)?, Some(Ir::Text(own)) if own.equals(&data) || saved_text(own) == saved_text(&data)) {
            row.define(Text::from_str("data", budget)?, Ir::Text(data), budget)?;
        }
        let mut rows = OwnedVec::new(budget)?;
        rows.push(row)?;
        let own = risunest_records::history::stored(Ir::Array(rows), position);
        Ok(Arc::new(Self { stored: stored.clone(), position, own }))
    }

    fn at(&self, index: usize) -> &HistoryRef {
        if index == self.position { &self.own } else { &self.stored }
    }
}

impl HistorySource for ReplyView {
    fn len(&self) -> usize { self.stored.len() }
    fn floor(&self) -> usize { self.stored.floor() }
    fn read(&self, index: usize, projection: Projection, budget: &Budget) -> Result<Ir, StageError> {
        self.at(index).read(index, projection, budget)
    }
    fn read_masked(&self, index: usize, projection: Projection, omit: HistoryMask, budget: &Budget) -> Result<Ir, StageError> {
        self.at(index).read_masked(index, projection, omit, budget)
    }
    fn is_record(&self, index: usize, budget: &Budget) -> Result<bool, StageError> { self.at(index).is_record(index, budget) }
}
