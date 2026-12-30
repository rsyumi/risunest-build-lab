//! What a waiting script or trigger of a send stores before it waits, and what other writers stored meanwhile.

use super::super::script_access::{self, unit_fence, Resolution, ScriptVariable};
use super::*;

/// The messages a waiting send read last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessagesRead { messages: Option<UnitFence>, count: i64 }

/// A copied conversation may still track the changing reroll anchor.
#[derive(Debug)]
pub(crate) enum WaitedMessages {
    Reroll,
    Follow { explicit: Option<StoredWindow>, paged: bool, known: Option<MessagesRead>, reply: Option<String> },
}

impl WaitedMessages {
    pub(crate) fn none() -> Self { Self::Reroll }

    pub(crate) fn follow(history: &StoredHistory, known: Option<MessagesRead>, reply: Option<&str>) -> Self {
        Self::Follow { explicit: history.explicit_window(), paged: history.window.is_some(), known, reply: reply.map(str::to_owned) }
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
    /// Fresh rows and their pinned source, with the absolute position of an owned reply.
    pub messages: Option<(MessagesRead, StoredHistory, Option<usize>)>,
}

type RecordFence = (RecordUnit, Option<script_access::UnitFence>);

const UNREAD_MESSAGES: &str = "unread-messages";

impl Waited {
    /// Whether a wait found other messages and could not read them.
    pub(crate) fn left_unread(error: &StoreError) -> bool { *error == invalid(UNREAD_MESSAGES) }
}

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
            let same = |before: &Option<UnitFence>, now: &Option<UnitFence>| before.is_none() || before == now;
            if !same(&record.fence.character, &fence.character) || !same(&record.fence.conversation, &fence.conversation) {
                return Err(invalid("stale-target"));
            }
            let foreign = record.joined.is_some() || fence.messages != record.fence.messages || fence.count != record.fence.count;
            let read = MessagesRead { messages: fence.messages, count: fence.count };
            let end = usize::try_from(read.count).map_err(|_| invalid("history-gap"))?;
            if foreign && messages.is_some() && end > 0 { follows = reroll_read(store.read_view(lease)?.0, &record, read.count)?; }
            let mut field = |name| history.conversation.as_object_mut().and_then(|fields| fields.remove(name));
            let mut waited = Waited { conversation_id: target.conversation_id.clone(), revision: history.revision, scriptstate: field("scriptstate"),
                globals: [globals, field("GLGlobalVariables")], note: [field("note"), field("authorNotePreset")], note_presets, records, messages: None };
            if let Some(WaitedMessages::Follow { explicit, paged, known, reply }) = messages.filter(|_| foreign) {
                let same = known.as_ref() == Some(&read);
                let follow = || -> StoreResult<_> {
                    let reply_at = match reply {
                        Some(id) => {
                            let Some(index) = reroll::output_position(store.read_view(lease)?.0, target, id)? else { return Ok(None) };
                            let index = usize::try_from(index).map_err(|_| invalid("history-gap"))?;
                            if index >= end { return Err(invalid("history-gap")); }
                            if explicit.is_some_and(|window| index < window.start) { return Ok(None); }
                            Some(index)
                        }
                        None => None,
                    };
                    // A physical suffix is disposable. An explicit window alone limits visibility. Whole messages need no reader
                    // for their other fields while a script waits again.
                    if let Some(window) = explicit {
                        let start = window.start.min(end);
                        history.window = Some(StoredWindow { start, ..*window });
                        history.messages = store.generation_read_rows(&target.character_id, &target.conversation_id,
                            lease, start..end, true, MAX_HISTORY_BYTES)?;
                    } else if *paged || query::message_bytes(store.read_view(lease)?.0, &target.library_identity, &target.character_id,
                        &target.conversation_id, 0..read.count)? > store.history_paging.map_or(COMPLETE_HISTORY_BYTES, |paging| paging.complete) {
                        let (start, rows) = store.generation_tail(&target.character_id, &target.conversation_id, lease, end, MAX_HISTORY_BYTES)?;
                        history.window = Some(StoredWindow { start, ended_at_all_before: false });
                        history.messages = rows;
                    } else {
                        history.messages = store.generation_read_rows(&target.character_id, &target.conversation_id,
                            lease, 0..end, true, COMPLETE_HISTORY_BYTES)?;
                    }
                    if history.total() != end { return Err(invalid("history-gap")); }
                    store.generation_attach_history(&mut history, &target.character_id, &target.conversation_id, lease, explicit.is_some())?;
                    Ok(Some((read, history, reply_at)))
                };
                if !same {
                    waited.messages = follow().map_err(|error| if past_history_limit(&error) || error.is_busy() { error } else { invalid(UNREAD_MESSAGES) })?;
                }
            }
            Ok(Some(waited))
        })?;
        if let Some(next) = follows { self.generation_replace_record(&owner.ticket, &record, &next)?; }
        Ok(waited)
    }
}
