use super::*;
use crate::persistent_store::{lww, reroll::{following_ids, project_reroll_tail, records_paid_row}};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

struct Segment {
    start: i64,
    rows: Vec<Value>,
    digest: String,
}

pub(super) fn output_position(db: &Connection, target: &Target, id: &str) -> StoreResult<Option<i64>> {
    let (first, last): (Option<i64>, Option<i64>) = db.prepare_cached(
        "SELECT MIN(message_index), MAX(message_index) FROM messages
         WHERE generation=?1 AND character_id=?2 AND conversation_id=?3 AND message_id=?4")?.query_row(
        params![target.library_identity, target.character_id, target.conversation_id, id],
        |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(if first == last { first } else { None })
}

fn anchor_position(db: &Connection, target: &Target, recovery: &Value) -> StoreResult<Option<i64>> {
    match recovery["anchorId"].as_str().filter(|id| !id.is_empty()) { Some(id) => output_position(db, target, id), None => Ok(None) }
}

// A moved first output can still locate the original for recovery even when projection is no longer safe. The question
// stays before the candidate, also when a message that came between it and the first output is gone from there.
fn reroll_anchor(db: &Connection, target: &Target, recovery: &Value) -> StoreResult<Option<(i64, i64)>> {
    let first = &recovery["firstOutput"];
    let (Some(id), Some(offset)) = (first["id"].as_str(), first["offset"].as_i64()) else { return Ok(None) };
    if id.is_empty() || offset < 0 { return Ok(None); }
    let Some(position) = output_position(db, target, id)? else { return Ok(None) };
    let after = anchor_position(db, target, recovery)?.map(|anchor| anchor + 1).filter(|after| *after <= position);
    Ok(Some((position, after.map_or(position - offset, |after| after.max(position - offset)))))
}

/// Where the attempt replaces from now, for the first reply at `index`. A recorded index can be older than the messages.
pub(super) fn reroll_start(db: &Connection, record: &Record, recovery: &Value, index: i64) -> StoreResult<Option<i64>> {
    if let Some(anchor) = anchor_position(db, &record.target, recovery)? { return Ok(Some((anchor + 1).min(index))); }
    // Without rows of its own before the reply, the attempt starts at the reply.
    Ok(record.preparation.as_ref().is_some_and(|value| value.edited_count.is_none()).then_some(index))
}

// Messages before the anchor may come and go. A row between it and the start belongs to another writer, unless the
// send's own edits put it there and recorded the start they left.
fn follows_anchor(db: &Connection, target: &Target, recovery: &Value, start: i64) -> StoreResult<bool> {
    Ok(recovery["startIndex"].as_i64() == Some(start) || anchor_position(db, target, recovery)?.is_some_and(|anchor| anchor + 1 == start))
}

// A plugin can move the entire range and edit the independent following rows.
// Earlier native rounds can themselves have been edited by a later round's scripts.
fn segment_digest(recovery: &Value, rows: &[Value]) -> StoreResult<String> {
    let following = following_ids(recovery).unwrap_or_default();
    let mut digest = Sha256::new();
    let fields = ["attemptId", "anchorId", "original", "responseCount", "firstOutput", "outputs"];
    for value in fields.iter().map(|key| &recovery[*key]).chain(rows.iter().filter(|row|
        !row["chatId"].as_str().is_some_and(|id| following.contains(id)))) {
        let bytes = risunest_sync_wire::payload_value::encode(value).map_err(lww::error)?;
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    Ok(hex::encode(digest.finalize()))
}

impl Record {
    /// Whether `row` belongs to the reroll: it stored the row as a reply, or this Continue goes on from another message.
    pub(super) fn rerolls(&self, recovery: &Value, row: &Value) -> bool {
        send_mode::tracks_reroll_output(recovery, row) || self.preparation.as_ref().is_some_and(|preparation| preparation.continues_added)
    }
}

impl PersistentStore {
    // The execution's final, fenced snapshot pins the generated rows without storing a second copy.
    pub(super) fn reroll_proof(&self, record: &Record, lease: &str, snapshot: &StoredHistory) -> StoreResult<Option<String>> {
        if !reroll_matches(record, &snapshot.conversation) { return Ok(None); }
        let recovery = &snapshot.conversation["rerollRecovery"];
        let end = output_index(record);
        let segment = self.reroll_segment(&record.target, lease, snapshot.revision, recovery, end)?;
        let Some(paid) = segment.rows.last() else { return Ok(None) };
        let Some(text) = paid["data"].as_str().filter(|text| !text.is_empty()) else { return Ok(None) };
        let id = output_message_id(record);
        if paid["chatId"] != id || !record.rerolls(recovery, paid) || !records_paid_row(recovery, id, paid)
            || record.output_hash.as_ref() != Some(&risunest_sync_wire::hash(text.as_bytes())) {
            return Ok(None);
        }
        Ok(Some(segment.digest))
    }

    fn reroll_rows(&self, target: &Target, lease: &str, revision: i64, start: usize, count: usize) -> StoreResult<Vec<Value>> {
        let end = start.checked_add(count).filter(|_| self.read_view(lease).is_ok_and(|(_, read)| read.revision == revision));
        self.generation_message_range(&target.character_id, &target.conversation_id, lease, start..end.ok_or_else(|| invalid("history-gap"))?, usize::MAX)
    }

    fn reroll_segment(&self, target: &Target, lease: &str, revision: i64, recovery: &Value, end: i64) -> StoreResult<Segment> {
        let db = self.read_view(lease)?.0;
        let start = reroll_anchor(db, target, recovery)?.map(|(_, start)| start).or_else(|| recovery["startIndex"].as_i64()).unwrap_or(end).clamp(0, end.max(0));
        let count = usize::try_from(end - start + 1).map_err(|_| invalid("reroll-anchor"))?;
        let index = usize::try_from(start).map_err(|_| invalid("reroll-anchor"))?;
        // Read only through the paid reply. Another writer's append is outside the replacement.
        let rows = self.reroll_rows(target, lease, revision, index, count)?;
        let digest = segment_digest(recovery, &rows)?;
        Ok(Segment { start, rows, digest })
    }

    /// The messages the send put behind its reply at `end`, as they are now, and those of other writers among them.
    fn reroll_rows_behind(&self, record: &Record, lease: &str, revision: i64, recovery: &Value, end: i64) -> StoreResult<(Vec<Value>, Vec<Value>)> {
        let (target, following) = (&record.target, following_ids(recovery).unwrap_or_default());
        let added: HashSet<&str> = record.reply_place.iter().flat_map(|place| &place.added).map(String::as_str)
            .filter(|id| !following.contains(id)).collect();
        if added.is_empty() { return Ok(Default::default()); }
        let last: Option<i64> = self.read_view(lease)?.0.query_row(
            "SELECT MAX(message_index) FROM messages WHERE generation=?1 AND character_id=?2 AND conversation_id=?3
             AND message_id IN (SELECT value FROM json_each(?4))",
            params![target.library_identity, target.character_id, target.conversation_id, serde_json::to_string(&added)?], |row| row.get(0))?;
        let Some(count) = last.and_then(|last| usize::try_from(last - end).ok()) else { return Ok(Default::default()) };
        let start = usize::try_from(end + 1).map_err(|_| invalid("reroll-anchor"))?;
        let rows = self.reroll_rows(target, lease, revision, start, count)?;
        Ok(rows.into_iter().partition(|row| row["chatId"].as_str().is_some_and(|id| added.contains(id))))
    }

    fn reroll_range(&self, record: &Record, claim: &RerollClaim, lease: &str, revision: i64, recovery: &Value, first: i64)
        -> StoreResult<Option<ConversationMutation>> {
        let db = self.read_view(lease)?.0;
        let paid_id = output_message_id(record);
        let end = if recovery["firstOutput"]["id"] == paid_id { first } else {
            let Some(end) = output_position(db, &record.target, paid_id)? else { return Ok(None) };
            if end < first { return Ok(None); }
            end
        };
        let mut segment = self.reroll_segment(&record.target, lease, revision, recovery, end)?;
        if claim.recovery_digest != segment.digest { return Ok(None); }
        let (added, others) = self.reroll_rows_behind(record, lease, revision, recovery, end)?;
        segment.rows.extend(added);
        let delete_count = (segment.rows.len() + others.len()) as i64;
        Ok(project_reroll_tail(recovery, &segment.rows, paid_id, || uuid::Uuid::new_v4().to_string())
            .map(|mut messages| {
                messages.extend(others);
                ConversationMutation::ReplaceRange {
                    character_id: record.target.character_id.clone(), conversation_id: record.target.conversation_id.clone(),
                    start: segment.start, delete_count, messages, conversation: None, configured_index: None, patch: None,
                }
            }))
    }

    fn reroll_commit(&mut self, record: &Record, claim: &RerollClaim) -> StoreResult<Option<WorkingSetCommit>> {
        let target = &record.target;
        if self.library_identity()? != target.library_identity || self.lww_binding_authority()? != target.binding_authority {
            return Ok(None);
        }
        let run = record.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        let Some(TerminalDecision::Normal { sequence, output_hash, .. }) = &run.terminal else {
            return Err(invalid("terminal-required"));
        };
        if record.phase != Phase::Completed || run.cancel.is_some() || run.dispatch_id.is_none()
            || !matches!(self.generation_output_receipt(record, *sequence, output_hash)?,
                ReceiptCheck::Verified(receipt) if !receipt.empty_choices()) {
            return Err(invalid("output-evidence-unavailable"));
        }
        self.generation_history_on_lease(target, |store, lease| {
            let Some(mut metadata) = store.read_conversation_metadata(&target.character_id, &target.conversation_id, Some(lease))?
                else { return Ok(None) };
            if !reroll_matches(record, &metadata.value.conversation) { return Ok(None); }
            let mut recovery = metadata.value.conversation["rerollRecovery"].take();
            let db = store.read_view(lease)?.0;
            let fence = capture_fence(db, target, metadata.value.total_messages)?;
            let anchor = reroll_anchor(db, target, &recovery)?;
            let range = match anchor {
                Some((first, start)) if follows_anchor(db, target, &recovery, start)?
                    && recovery["firstOutput"]["id"].as_str().is_some_and(|id| recovery["outputs"].get(id).is_some())
                    && fence.character == record.fence.character && fence.conversation == record.fence.conversation =>
                    store.reroll_range(record, claim, lease, metadata.revision, &recovery, first)?,
                _ => None,
            };
            let key = send_effect_unit_keys(target)?.reroll_recovery;
            let mutation = if range.is_some() {
                UnitMutation::Delete { key }
            } else {
                // A completed resend can own several replies. Keep all of them when the page restores
                // the original, including when a later renderer has to reopen the history window.
                let outputs = recovery["outputs"].as_object_mut().ok_or_else(|| invalid("reroll-recovery"))?;
                let had_outputs = !outputs.is_empty();
                outputs.clear();
                let relocated = match anchor {
                    Some((_, start)) if recovery["startIndex"] != start.max(0) => {
                        recovery["startIndex"] = Value::from(start.max(0));
                        true
                    }
                    Some(_) => false,
                    None => recovery.as_object_mut().and_then(|o| o.shift_remove("firstOutput")).is_some(),
                };
                if !had_outputs && !relocated { return Ok(None); }
                UnitMutation::Set { key, value: recovery }
            };
            Ok(Some(WorkingSetCommit {
                expected_revision: metadata.revision, request_id: Some(uuid::Uuid::new_v4().to_string()),
                binding_authority: Some(target.binding_authority),
                unit_mutations: Some(vec![mutation]), conversations: range.map(|range| vec![range]), ..Default::default()
            }))
        })
    }

    fn set_reroll_disposition(&mut self, ticket: &Ticket, record: &Record, disposition: RerollDisposition) -> StoreResult<RerollDisposition> {
        let mut next = record.clone();
        next.reroll.as_mut().ok_or_else(|| invalid("reroll-recovery"))?.disposition = disposition.clone();
        self.generation_replace_record(ticket, record, &next)?;
        Ok(disposition)
    }

    // A crash can leave the projection's intent or its committed receipt ahead of the journal.
    fn resolve_reroll(&mut self, ticket: &Ticket, record: &Record) -> StoreResult<RerollDisposition> {
        let Some(RerollClaim { disposition: RerollDisposition::Issued { request_id, digest, expected_revision, retained }, .. }) = &record.reroll
            else { return Err(invalid("reroll-recovery")) };
        self.waiting_for_admission(|store| store.lww_recover_intents())?;
        if self.library_identity()? != record.target.library_identity { return Err(invalid("stale-target")); }
        let pending: bool = self.device_store()?.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1 AND complete=0)", [request_id], |row| row.get(0))?;
        if pending { return Err(StoreError::CommitBusy); }
        let receipt = match read_receipt(&self.connection, request_id)? {
            // A release that does not know the journal applied the intent and removed its receipt.
            None if record.session.as_deref() != Some(runtime_session_id()) && self.lww_request_written(request_id)? =>
                expected_revision.checked_add(1).map(|revision| (digest.clone(), revision)),
            receipt => receipt,
        };
        let disposition = match receipt {
            Some((actual, revision)) if &actual == digest && expected_revision.checked_add(1) == Some(revision) => {
                let proof = EffectReceipt { request_id: request_id.clone(), digest: actual, revision, request_digest: None };
                if *retained { RerollDisposition::Retained(proof) } else { RerollDisposition::Projected(proof) }
            }
            Some(_) => return Err(invalid("receipt-integrity")),
            None if self.lww_request_unreserved(request_id)? => RerollDisposition::Pending,
            None => return Err(StoreError::CommitBusy),
        };
        self.set_reroll_disposition(ticket, record, disposition)
    }

    pub(crate) fn generation_finish_reroll(&mut self, ticket: &Ticket, action: RerollAction, document: &str)
        -> StoreResult<RerollDisposition> {
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let recover = matches!(action, RerollAction::Recover);
        let mut retries = 0;
        loop {
            let record = self.generation_projection_record(ticket)?;
            if !record.phase.terminal() || record.attempt.is_some() { return Err(StoreError::CommitBusy); }
            let Some(claim) = &record.reroll else { return Ok(RerollDisposition::Released) };
            let attached = record.session.as_deref() == Some(runtime_session_id()) && claim.document == document;
            if !recover && !attached { return Err(invalid("stale-owner")); }
            match &claim.disposition {
                RerollDisposition::Released => return Ok(RerollDisposition::Released),
                RerollDisposition::Projected(proof) | RerollDisposition::Retained(proof) => {
                    if self.library_identity()? != record.target.library_identity
                        || self.lww_binding_authority()? != record.target.binding_authority
                        || !settled_write_proven(&self.connection, &record, &proof.request_id, &proof.digest, proof.revision)? {
                        return Err(invalid("receipt-integrity"));
                    }
                    return Ok(claim.disposition.clone());
                }
                RerollDisposition::Issued { .. } => {
                    self.resolve_reroll(ticket, &record)?;
                    continue;
                }
                RerollDisposition::Pending => {}
            }
            if recover && attached { return Ok(RerollDisposition::Pending); }
            if matches!(action, RerollAction::Release) || recover && reroll_waiting_child(&record) {
                return self.set_reroll_disposition(ticket, &record, RerollDisposition::Released);
            }
            let Some(commit) = self.reroll_commit(&record, claim)? else {
                return self.set_reroll_disposition(ticket, &record, RerollDisposition::Released);
            };
            let mut issued = record.clone();
            issued.reroll.as_mut().ok_or_else(|| invalid("reroll-recovery"))?.disposition = RerollDisposition::Issued {
                request_id: commit.request_id.clone().ok_or_else(|| invalid("request-id"))?,
                digest: lww::commit_intent_digest(&commit)?, expected_revision: commit.expected_revision,
                retained: commit.conversations.is_none(),
            };
            // Reserve both together. This is independent of the provider's output receipt.
            let journal = |tx: &Connection| replace_record_in(tx, ticket, &record, &issued, None);
            let result = self.waiting_for_admission(|store| store.commit_holding_inner(&commit, None, Some(&journal), |store| {
                let db = store.generation_device_lock()?;
                let current = read_journal(&db)?.ok_or_else(|| invalid("expired-ticket"))?;
                if current.record(ticket)? != &issued || lww::authority(&db)? != record.target.binding_authority {
                    return Err(invalid("stale-owner"));
                }
                Ok(DeviceBarrier { _connection: db })
            }));
            let current = self.generation_projection_record(ticket)?;
            if current == issued {
                let disposition = self.resolve_reroll(ticket, &issued)?;
                if !matches!(disposition, RerollDisposition::Pending) { return Ok(disposition); }
            }
            if matches!(result, Err(StoreError::RevisionConflict { .. })) && retries < MAX_REVISION_RETRIES {
                retries += 1;
                continue;
            }
            result?;
            return Err(invalid("receipt-missing"));
        }
    }
}
