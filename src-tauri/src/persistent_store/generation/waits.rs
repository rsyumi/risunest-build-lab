//! What a waiting script or trigger of a send stores before it waits, and what other writers stored meanwhile.

use super::super::script_access::{self, unit_fence, Resolution, ScriptVariable};
use super::*;

/// The messages a waiting send read last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessagesRead { messages: Option<UnitFence>, count: i64 }

/// The messages a wait reads again: from `start` on, `whole` as [`PersistentStore::generation_read_rows`] takes it.
#[derive(Debug)]
pub(crate) struct WaitedMessages {
    pub start: usize,
    pub whole: bool,
    pub known: Option<MessagesRead>,
    pub lua_history: Option<LuaHistorySource>,
}

impl WaitedMessages {
    /// No rows, for a run that keeps the messages it has. The reply of a reroll still goes behind the stored ones.
    pub(crate) fn none() -> Self { Self { start: usize::MAX, whole: false, known: None, lua_history: None } }
}

/// The Lua job still holds the previous prefix. Switch it only when the trigger accepts the matching suffix.
#[derive(Debug)]
pub(crate) struct MessageUpdate {
    read: MessagesRead,
    prefix: Option<(LuaHistorySource, LuaHistorySource)>,
}

impl MessageUpdate {
    pub(crate) fn adopt(self) -> StoreResult<MessagesRead> {
        if let Some((current, next)) = self.prefix { current.replace_with(next)?; }
        Ok(self.read)
    }
}

/// The stored conversation as a waiting send reads it again.
#[derive(Debug)]
pub(crate) struct Waited {
    pub conversation_id: String,
    pub revision: i64,
    pub scriptstate: Option<Value>,
    /// The root's `globalChatVariables` and the conversation's `GLGlobalVariables`.
    pub globals: [Option<Value>; 2],
    /// The conversation's `note` and `authorNotePreset`, with the root's notes for a linked one.
    pub note: [Option<Value>; 2],
    pub note_presets: Option<Value>,
    /// The records that others or this send wrote since `fences`.
    pub records: Vec<(RecordFence, Option<Value>)>,
    pub messages: Option<(Vec<Value>, MessageUpdate)>,
}

type RecordFence = (RecordUnit, Option<script_access::UnitFence>);

/// The revisions before and after a waiting send stored what it wrote, equal when the store held that already.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeptWrites { pub before: i64, pub after: i64 }

impl PersistentStore {
    /// Stores the variables and records a start trigger wrote before it waits, as a writer beside its own send. The record
    /// of the send does not take part, so a crash leaves them as TypeScript does. Nothing while a commit of the send is open.
    pub(crate) fn generation_keep_waiting_writes(&mut self, owner: &Owner, variables: &[(String, ScriptVariable)], records: &[PreparedRecord])
        -> StoreResult<Option<KeptWrites>> {
        let record = self.generation_record(&owner.ticket)?;
        require_owner(&record, owner)?;
        if record.phase.terminal() || record.attempt.is_some() { return Ok(None); }
        let target = script_access::Target { character_id: record.target.character_id.clone(), conversation_id: record.target.conversation_id.clone(),
            library_identity: record.target.library_identity.clone(), binding_authority: record.target.binding_authority };
        let view = self.script_read_view(&target)?;
        let (before, existence) = (view.revision, view.existence.clone());
        let records = records.iter().filter_map(|record| view.unit(&target, &record.unit).map(|current| settled(record, current)).transpose())
            .collect::<StoreResult<Vec<_>>>();
        view.close()?;
        let staged = self.script_prepare_with_note(&target, &existence, None, &BTreeMap::new(), &[], variables, None, &records?, before)?;
        let Some(attempt) = staged.attempt else { return Ok(Some(KeptWrites { before, after: before })) };
        match self.script_issue_unprotected(&attempt, &target, || Ok(()))? {
            Resolution::Committed(after) => Ok(Some(KeptWrites { before, after })),
            Resolution::NotCommitted => Err(StoreError::RevisionConflict { expected: before, actual: before }),
            // The next try finds the variables stored if this commit landed.
            Resolution::Unresolved(_) => Err(StoreError::CommitBusy),
        }
    }

    /// What the store holds past the revision `seen`. The messages come with it once another writer changed them, and not
    /// for the send's own commits. A reroll whose start trigger reads them goes on behind the last one.
    pub(crate) fn generation_waited(&mut self, owner: &Owner, seen: i64, messages: Option<&WaitedMessages>, fences: &[RecordFence])
        -> StoreResult<Option<Waited>> {
        if self.revision()? == seen { return Ok(None); }
        let record = self.generation_record(&owner.ticket)?;
        require_owner(&record, owner)?;
        // The record does not know yet what a commit without its outcome stored.
        if record.phase.terminal() || record.attempt.is_some() { return Ok(None); }
        let target = &record.target;
        let mut follows = None;
        let waited = self.generation_history_on_lease(target, |store, lease| {
            let written = fences.iter().map(|(unit, known)| {
                let fence = unit_fence(store.read_view(lease)?.0, unit, &target.character_id, &target.conversation_id)?;
                Ok((fence != *known).then(|| (unit.clone(), fence)))
            }).filter_map(StoreResult::transpose).collect::<StoreResult<Vec<RecordFence>>>()?;
            let (mut character, mut conversation) = (Vec::new(), vec!["scriptstate", "GLGlobalVariables", "note", "authorNotePreset"]);
            for (unit, _) in &written {
                match unit {
                    RecordUnit::Character(field) => character.push(*field),
                    RecordUnit::LocalLore => conversation.push("localLore"),
                    RecordUnit::Persona(_) => {}
                }
            }
            let (mut history, fence) = store.generation_fields_at_lease(target, &character, &conversation, lease)?;
            let shared = |name: &str| StoreResult::Ok(store.read_named_fields(FieldRecord::Root, &[name], Some(lease))?.and_then(|mut fields| fields.remove(name)));
            let globals = shared("globalChatVariables")?;
            let records = written.into_iter().map(|(unit, fence)| {
                let value = match &unit {
                    RecordUnit::Character(field) => history.character.get(*field).cloned(),
                    RecordUnit::LocalLore => history.conversation.get("localLore").cloned(),
                    RecordUnit::Persona(id) => shared("personas")?.and_then(|personas| personas.as_array()?.iter()
                        .find(|persona| persona["id"] == id.as_str())?.get("personaPrompt").cloned()),
                };
                let value = unit.loaded(value);
                Ok(((unit, fence), value))
            }).collect::<StoreResult<Vec<_>>>()?;
            let note_presets = if history.conversation.get("authorNotePreset").is_some() { shared("authorNotePresets")? } else { None };
            let foreign = record.joined.is_some() || fence.messages != record.fence.messages || fence.count != record.fence.count;
            let read = MessagesRead { messages: fence.messages, count: fence.count };
            let end = usize::try_from(read.count).map_err(|_| invalid("history-gap"))?;
            if foreign && messages.is_some() && end > 0 { follows = reroll_read(store.read_view(lease)?.0, &record, read.count)?; }
            let rows = match messages.filter(|wanted| foreign && wanted.start <= end && wanted.known.as_ref() != Some(&read)) {
                Some(wanted) => match store.generation_read_rows(&target.character_id, &target.conversation_id, lease, wanted.start..end,
                    wanted.whole, MAX_HISTORY_BYTES) {
                    Err(failure) if failure == invalid("history-limit") => None,
                    rows => {
                        let rows = rows?;
                        let prefix = wanted.lua_history.as_ref().map(|current| store.take_lua_history_source(
                            &target.character_id, &target.conversation_id, lease, wanted.start).map(|next| (current.clone(), next))).transpose()?;
                        Some((rows, MessageUpdate { read, prefix }))
                    }
                },
                None => None,
            };
            let mut field = |name| history.conversation.as_object_mut().and_then(|fields| fields.remove(name));
            Ok(Some(Waited { conversation_id: target.conversation_id.clone(), revision: history.revision, scriptstate: field("scriptstate"), globals: [globals, field("GLGlobalVariables")],
                note: [field("note"), field("authorNotePreset")], note_presets, records, messages: rows }))
        })?;
        if let Some(next) = follows { self.generation_replace_record(&owner.ticket, &record, &next)?; }
        Ok(waited)
    }
}
