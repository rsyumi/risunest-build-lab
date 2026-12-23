//! What other writers store while the output trigger waits, which TypeScript reads in the conversation of the page after
//! each wait.

use super::{ListenerWrites, PreparationSnapshot};
use crate::native_generation::{lua_admission::LuaRecords, preparation_effects::saved_text, prepare,
    wait_reads::{global_variables, globals, ir, variable, Globals}};
use crate::persistent_store::generation::{MessagesRead, Waited, WaitedMessages};
use risunest_ir::stage::{Effect, MessageEdit, StageError};
use risunest_ir::{Budget, Text, Value as Ir};
use risunest_prompt::response::{ResponseEffect, ResponseStage};
use risunest_records::root::copy;
use serde_json::{Map, Value};
use std::sync::Arc;

/// Reads the store past a revision. It finds nothing while the store is closed, which the next wait tries again.
pub(in crate::native_generation) type StoreWaits = Arc<dyn Fn(i64, Option<&WaitedMessages>) -> Option<Waited> + Send + Sync>;

pub(super) struct OutputReads<'a> {
    store: Option<&'a StoreWaits>,
    /// The `chatId` of the reply, or none for a reply without choices.
    reply: Option<&'a str>,
    revision: i64,
    pub(super) globals: Globals,
    messages: Option<MessagesRead>,
    /// Whether the trigger reads the messages with every field.
    whole: Option<bool>,
    /// What the trigger still has to read.
    changed: Vec<Effect>,
    /// The messages and global variables that the scripts of the trigger still have to read.
    unread: Vec<Effect>,
}

impl<'a> OutputReads<'a> {
    pub(super) fn new(store: Option<&'a StoreWaits>, snapshot: &PreparationSnapshot, reply: Option<&'a str>) -> Self {
        let globals = globals(snapshot.root.get("globalChatVariables").cloned(), snapshot.history.conversation.get("GLGlobalVariables").cloned());
        Self { store, reply, revision: snapshot.history.revision, globals, messages: None, whole: None, changed: Vec::new(), unread: Vec::new() }
    }

    /// Reads the store after a wait and returns what changed. `messages` is unset once the trigger has message edits of
    /// its own, whose places another list would not have.
    pub(super) fn read(&mut self, stage: &ResponseStage, snapshot: &PreparationSnapshot, writes: &mut ListenerWrites, messages: bool,
        budget: &Budget) -> Result<Vec<Effect>, StageError> {
        let Some(store) = self.store else { return Ok(Vec::new()) };
        let pending = stage.pending_effects();
        let whole = &mut self.whole;
        let wanted = (messages && !stage.edits_messages()).then(|| WaitedMessages { start: snapshot.history.offset(), known: self.messages.clone(),
            whole: *whole.get_or_insert_with(|| prepare::names_stored_rows([&snapshot.root, &snapshot.preset, &snapshot.history.character,
                &snapshot.history.conversation])) });
        let Some(Waited { revision, scriptstate, globals: [shared, own], messages }) = store(self.revision, wanted.as_ref()) else { return Ok(Vec::new()) };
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
        if let Some((rows, read)) = messages {
            self.messages = Some(read);
            if let Some((list, rows, reply)) = self.with_reply(stage, rows, budget)? {
                effects.push(Effect::Message(MessageEdit::Replace { messages: list }));
                writes.saved.rebase(rows, reply, pending.len());
            }
        }
        for effect in &effects { self.changed.push(effect.copy(budget)?); }
        Ok(effects)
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

    /// Hands the trigger what [`Self::read`] found. Its scripts read it too, from `records` once they are `seeded`.
    /// Returns whether the global variables changed.
    pub(super) fn apply(&mut self, stage: &mut ResponseStage, records: &mut LuaRecords, seeded: bool, budget: &Budget) -> Result<bool, StageError> {
        let mut switched = false;
        for effect in std::mem::take(&mut self.changed) {
            stage.observe(&effect, budget)?;
            if matches!(effect, Effect::ChatVariable { .. }) { continue; }
            switched |= matches!(effect, Effect::GlobalVariables { .. });
            self.unread.retain(|older| std::mem::discriminant(older) != std::mem::discriminant(&effect));
            self.unread.push(effect);
        }
        if seeded { self.seeded(records, budget)?; }
        Ok(switched)
    }

    pub(super) fn seeded(&mut self, records: &mut LuaRecords, budget: &Budget) -> Result<(), StageError> {
        if self.unread.is_empty() { return Ok(()); }
        let unread = std::mem::take(&mut self.unread);
        records.observe(&unread.iter().collect::<Vec<_>>(), budget)
    }
}
