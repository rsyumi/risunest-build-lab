//! What a waiting script or trigger of a send stores before it waits, and what other writers stored meanwhile.

use super::super::script_access::{self, Resolution, ScriptVariable};
use super::*;

/// The messages a waiting send read last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessagesRead { messages: Option<UnitFence>, count: i64 }

/// The messages a wait reads again: from `start` on, `whole` as [`PersistentStore::generation_read_rows`] takes it.
#[derive(Debug)]
pub(crate) struct WaitedMessages { pub start: usize, pub whole: bool, pub known: Option<MessagesRead> }

/// The stored conversation as a waiting send reads it again.
#[derive(Debug)]
pub(crate) struct Waited {
    pub revision: i64,
    pub scriptstate: Option<Value>,
    /// The root's `globalChatVariables` and the conversation's `GLGlobalVariables`.
    pub globals: [Option<Value>; 2],
    pub messages: Option<(Vec<Value>, MessagesRead)>,
}

/// The revisions before and after a waiting send stored its variables, equal when the store held them already.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeptVariables { pub before: i64, pub after: i64 }

impl PersistentStore {
    /// Stores the variables a start trigger wrote before it waits, as a writer beside its own send. The record of the send
    /// does not take part, so a crash leaves them as TypeScript does. Nothing while a commit of the send is open.
    pub(crate) fn generation_keep_waiting_variables(&mut self, owner: &Owner, variables: &[(String, ScriptVariable)]) -> StoreResult<Option<KeptVariables>> {
        let record = self.generation_record(&owner.ticket)?;
        require_owner(&record, owner)?;
        if record.phase.terminal() || record.attempt.is_some() { return Ok(None); }
        let target = script_access::Target { character_id: record.target.character_id.clone(), conversation_id: record.target.conversation_id.clone(),
            library_identity: record.target.library_identity.clone(), binding_authority: record.target.binding_authority };
        let view = self.script_read_view(&target)?;
        let (before, existence) = (view.revision, view.existence.clone());
        view.close()?;
        let staged = self.script_prepare_with_note(&target, &existence, None, &BTreeMap::new(), &[], variables, None, &[], before)?;
        let Some(attempt) = staged.attempt else { return Ok(Some(KeptVariables { before, after: before })) };
        match self.script_issue_unprotected(&attempt, &target, || Ok(()))? {
            Resolution::Committed(after) => Ok(Some(KeptVariables { before, after })),
            Resolution::NotCommitted => Err(StoreError::RevisionConflict { expected: before, actual: before }),
            // The next try finds the variables stored if this commit landed.
            Resolution::Unresolved(_) => Err(StoreError::CommitBusy),
        }
    }

    /// What the store holds past the revision `seen`. The messages come with it once another writer changed them, and not
    /// for the send's own commits.
    pub(crate) fn generation_waited(&mut self, owner: &Owner, seen: i64, messages: Option<&WaitedMessages>) -> StoreResult<Option<Waited>> {
        if self.revision()? == seen { return Ok(None); }
        let record = self.generation_record(&owner.ticket)?;
        require_owner(&record, owner)?;
        // The record does not know yet what a commit without its outcome stored.
        if record.phase.terminal() || record.attempt.is_some() { return Ok(None); }
        let target = &record.target;
        self.generation_history_on_lease(target, |store, lease| {
            let (mut history, fence) = store.generation_fields_at_lease(target, &[], &["scriptstate", "GLGlobalVariables"], lease)?;
            let shared = store.read_named_fields(FieldRecord::Root, &["globalChatVariables"], Some(lease))?
                .and_then(|mut fields| fields.remove("globalChatVariables"));
            let foreign = record.joined.is_some() || fence.messages != record.fence.messages || fence.count != record.fence.count;
            let read = MessagesRead { messages: fence.messages, count: fence.count };
            let end = usize::try_from(read.count).map_err(|_| invalid("history-gap"))?;
            let rows = match messages.filter(|wanted| foreign && wanted.start <= end && wanted.known.as_ref() != Some(&read)) {
                Some(wanted) => match store.generation_read_rows(&target.character_id, &target.conversation_id, lease, wanted.start..end,
                    wanted.whole, MAX_HISTORY_BYTES) {
                    Err(failure) if failure == invalid("history-limit") => None,
                    rows => Some((rows?, read)),
                },
                None => None,
            };
            let mut field = |name| history.conversation.as_object_mut().and_then(|fields| fields.remove(name));
            Ok(Some(Waited { revision: history.revision, scriptstate: field("scriptstate"), globals: [shared, field("GLGlobalVariables")], messages: rows }))
        })
    }
}
