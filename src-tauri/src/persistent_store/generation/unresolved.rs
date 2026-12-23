//! The end of a send whose record can no longer settle. It frees the conversation and keeps what the library holds.

use super::*;

/// The journal refused the record itself, so the same write can never succeed.
pub(super) fn refused(error: &StoreError) -> bool {
    matches!(error, StoreError::Validation { message } if message.starts_with("native-generation:protection-"))
}

/// No later pass over the record of a dead session can succeed either. An attempt without any proof is dropped when the next
/// process first opens the store.
pub(super) fn unresolvable(error: &StoreError) -> bool {
    matches!(error, StoreError::Validation { message } if message.starts_with("native-generation:")) && *error != invalid("receipt-missing")
}

impl PersistentStore {
    /// Ends the send as an interrupted one. Its rows stay, and the saved text of its reply is stored first.
    pub(super) fn generation_end_unresolved(&mut self, ticket: &Ticket, cause: &StoreError) -> StoreResult<Record> {
        crate::nlog!("warn", "native generation {} ends unsettled: {cause}", ticket.sequence.0);
        // The commit of a reply may have stored the text already.
        if self.generation_record(ticket)?.attempt.is_some_and(|attempt| !matches!(attempt.kind, AttemptKind::Output { .. })) {
            let recovered = self.generation_release_attempt(ticket, false)
                .and_then(|released| self.generation_recover_record(ticket, &released, true));
            match recovered {
                Ok(_) | Err(StoreError::Validation { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        self.generation_release_attempt(ticket, true)
    }

    // Takes the attempt from the record. Only the revision of a commit that the library proves stays.
    fn generation_release_attempt(&mut self, ticket: &Ticket, end: bool) -> StoreResult<Record> {
        let library = &self.connection;
        let tx = self.device_store.as_mut().map_err(|error| error.clone())?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        let previous = journal.record(ticket)?.clone();
        let end = end && !previous.phase.terminal();
        if previous.attempt.is_none() && !end { return Ok(previous); }
        let mut next = previous.clone();
        if let Some(attempt) = &previous.attempt {
            // A stored intent can still apply.
            if tx.query_row("SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1)", [&attempt.request_id], |row| row.get(0))? {
                return Err(StoreError::CommitBusy);
            }
            let proven = read_receipt(library, &attempt.request_id)?.filter(|(digest, revision)|
                *digest == attempt.intent_digest && attempt.expected_revision.checked_add(1) == Some(*revision));
            next.committed_revision = next.committed_revision.max(proven.map(|(_, revision)| revision));
            next.clear_unapplied_attempt(library)?;
        }
        if matches!(next.tool_write, Some(ToolWrite::Pending)) { next.tool_write = None; }
        if end { next.phase = Phase::Interrupted; }
        match store_record(&tx, &mut journal, ticket.sequence.0, &next) {
            // A preparation that chose another end refuses this one. The journal takes a stale record in any state.
            Err(error) if end && refused(&error) => {
                next.phase = Phase::Stale;
                store_record(&tx, &mut journal, ticket.sequence.0, &next)?;
            }
            stored => stored?,
        }
        tx.commit()?;
        Ok(next)
    }
}
