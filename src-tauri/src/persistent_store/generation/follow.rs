//! A send whose conversation another writer changes. The write stays and the send goes on, while its reply still has a place.

use super::*;

/// Where the reply goes, or where it is once stored, and how many messages the conversation then has.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Joined { pub(super) index: i64, pub(super) count: i64 }

impl Joined {
    pub(super) fn valid(&self) -> bool { self.count >= 0 && (0..=self.count).contains(&self.index) }
}

/// Where a streamed reply has its row since the response began: after this message, or at `index` when nothing marks the place.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct StreamPlace { pub(super) index: i64, pub(super) after: Option<String> }

/// How many messages came after the one a reroll starts from, by this send or before its start trigger ended.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct RerollRows { pub(super) anchor: String, pub(super) count: i64 }

// Before the send has read its messages, it takes the conversation as it finds it.
fn reply_index(db: &Connection, record: &Record, count: i64) -> StoreResult<Option<i64>> {
    let target = &record.target;
    if record.checkpoint != 0 {
        if !reply_stored(record) { return Ok(Some((count - i64::from(continues(record))).max(0))); }
        return reroll::output_position(db, target, output_message_id(record));
    }
    let Some(preparation) = record.preparation.as_ref() else { return Ok(Some(count)) };
    let reading = matches!(preparation.normalization, Normalization::Pending { .. });
    let rerolls = preparation.reroll_attempt.is_some();
    if let Some(place) = &record.stream_place {
        let after = match place.after.as_deref() { Some(id) => reroll::output_position(db, target, id)?, None => None };
        if rerolls && place.after.is_some() && after.is_none() { return Ok(None); }
        return Ok(Some(after.map_or(place.index, |index| index + 1).min(count)));
    }
    if preparation.mode.is_continue() {
        if reading && !rerolls { return Ok((count > 0).then_some(count - 1)); }
        let Some(id) = preparation.continued_message_id.as_deref().or(preparation.tail_id.as_deref()) else { return Ok(None) };
        return Ok(reroll::output_position(db, target, id)?.filter(|index| !reading && !rerolls || index + 1 == count));
    }
    if !rerolls { return Ok(Some(count)); }
    // A reroll replaces the messages after its anchor, so only the send's own may follow it.
    let Some(tail) = preparation.tail_id.as_deref() else { return Ok((count == 0 && record.fence.count == 0).then_some(0)) };
    let index = reroll::output_position(db, target, tail)?.map(|index| index + 1).filter(|index| *index == count);
    let Some(rows) = preparation.reroll_rows.as_ref().filter(|_| index.is_some()) else { return Ok(index) };
    let anchor = reroll::output_position(db, target, &rows.anchor)?;
    Ok(index.filter(|_| anchor == Some(count - 1 - rows.count)))
}

/// The record of a reroll whose start trigger reads the messages again. What came behind its anchor until then belongs to it.
/// Without the anchor the candidate begins where the messages end.
pub(super) fn reroll_read(db: &Connection, record: &Record, count: i64) -> StoreResult<Option<Record>> {
    let waits = |preparation: &&Preparation| !preparation.ready && preparation.reroll_attempt.is_some() && !preparation.mode.is_continue();
    let Some(preparation) = record.preparation.as_ref().filter(waits) else { return Ok(None) };
    let tail: Option<String> = db.query_row("SELECT message_id FROM messages WHERE generation=?1 AND character_id=?2 AND conversation_id=?3 AND message_index=?4",
        params![record.target.library_identity, record.target.character_id, record.target.conversation_id, count - 1], |row| row.get(0))?;
    let Some(tail) = tail.filter(|id| !id.is_empty() && id.len() <= 512) else { return Ok(None) };
    let rows = match preparation.reroll_rows.as_ref().map(|rows| &rows.anchor).or(preparation.tail_id.as_ref()) {
        Some(anchor) => reroll::output_position(db, &record.target, anchor)?.filter(|index| index + 1 < count)
            .map(|index| RerollRows { anchor: anchor.clone(), count: count - 1 - index }),
        None => None,
    };
    if preparation.tail_id.as_ref() == Some(&tail) && preparation.reroll_rows == rows { return Ok(None); }
    let mut next = record.clone();
    if let Some(preparation) = &mut next.preparation { (preparation.tail_id, preparation.reroll_rows) = (Some(tail), rows); }
    Ok(Some(next))
}

pub(super) fn text_hash(row: &Value) -> String {
    risunest_sync_wire::hash(row["data"].as_str().unwrap_or_default().as_bytes())
}

impl Record {
    /// The record once its response streams a new reply, which then has a place among the messages. `after` is the last one.
    pub(super) fn streams_after(&self, after: Option<&str>) -> Option<Self> {
        if continues(self) || self.checkpoint != 0 || self.stream_place.is_some() || stream_partial_execution(self).is_none() { return None; }
        let mut next = self.clone();
        next.stream_place = Some(StreamPlace { index: output_index(self), after: after.filter(|id| id.len() <= 512).map(str::to_owned) });
        Some(next)
    }

    /// Whether the row still has the text the send left or read there. Only another writer's change needs the comparison.
    pub(super) fn keeps_text(&self, row: &Value) -> bool {
        let known = if self.checkpoint > 0 { self.output_hash.as_ref() } else { self.continued_hash.as_ref() };
        self.joined.is_none() || known.is_none_or(|known| *known == text_hash(row))
    }

    /// The text this commit gives the continued message, once a response goes on from it.
    pub(super) fn continued_text_in(&self, commit: &WorkingSetCommit) -> Option<String> {
        self.continued_hash.as_ref()?;
        let index = output_index(self);
        commit.conversations.iter().flatten().find_map(|range| match range {
            ConversationMutation::ReplaceRange { start, messages, .. } =>
                usize::try_from(index - start).ok().and_then(|at| messages.get(at)).map(text_hash),
            _ => None,
        })
    }

    pub(super) fn join(&mut self, joined: Joined) {
        // A reply that is gone stays gone. One without choices has no row, so its place can be the end.
        if let Some(place) = &mut self.reply_place {
            (place.index, place.count) = (place.index.and(Some(joined.index)).filter(|index| *index < joined.count), joined.count);
        }
        if let Some(window) = self.preparation.as_mut().and_then(|value| value.window.as_mut()) {
            window.start = window.start.min(usize::try_from(joined.index).unwrap_or(0));
        }
        self.joined = Some(joined);
    }

    fn followed(&self, fence: Fence, index: i64) -> Self {
        let mut next = self.clone();
        if let Some(preparation) = &mut next.preparation {
            // The IDs and the summaries that chose the window belong to the messages before the change.
            if let Normalization::Pending { assignments } = &mut preparation.normalization {
                *assignments = None;
                if preparation.hypa_v3_window.take().is_some() { preparation.window = None; }
            }
        }
        if fence.messages != self.fence.messages || fence.count != self.fence.count {
            next.join(Joined { index, count: fence.count });
        }
        next.fence = fence;
        next
    }
}

impl PersistentStore {
    /// The record over the messages as they are now. `None` when the target or the place of the reply is gone.
    pub(super) fn generation_followed(&mut self, previous: &Record) -> StoreResult<Option<Record>> {
        let followed = self.generation_history_on_lease(&previous.target, |store, lease| {
            let (_, fence) = store.generation_fields_at_lease(&previous.target, &[], &[], lease)?;
            let summary = previous.preparation.as_ref().filter(|value| matches!(value.normalization, Normalization::Pending { .. }))
                .and_then(|value| value.hypa_v3_window.as_ref());
            if fence == previous.fence && match summary {
                Some(window) => store.generation_hypa_v3_summary_fence(&previous.target, lease)? == window.summary,
                None => true,
            } { return Ok(Some(previous.clone())); }
            // A target deleted and created again is another one.
            let same = |before: &Option<UnitFence>, now: &Option<UnitFence>| before.is_none() || before == now;
            if !same(&previous.fence.character, &fence.character) || !same(&previous.fence.conversation, &fence.conversation) { return Ok(None); }
            let (db, _) = store.read_view(lease)?;
            Ok(reply_index(db, previous, fence.count)?.map(|index| previous.followed(fence, index)))
        });
        match followed { Err(StoreError::Validation { .. }) => Ok(None), followed => followed }
    }

    /// Stores what [`Self::generation_followed`] finds for an open record with no commit of its own pending.
    pub(super) fn generation_follow(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Option<Record>> {
        if previous.phase.terminal() || previous.attempt.is_some() { return Ok(Some(previous.clone())); }
        let Some(next) = self.generation_followed(previous)? else { return Ok(None) };
        if next != *previous {
            match self.generation_replace_record(ticket, previous, &next) {
                // A place that the journal cannot hold is none.
                Err(error) if unresolved::refused(&error) => return Ok(None),
                stored => stored?,
            }
        }
        Ok(Some(next))
    }

    /// What `read` returns under the record's fence, once the record follows the messages it reads. `None` when the target
    /// or the place of the reply is gone, or when the read itself refuses the target.
    pub(super) fn generation_read_followed<T>(&mut self, ticket: &Ticket, previous: &mut Record,
        mut read: impl FnMut(&mut Self, &Record) -> StoreResult<(T, Fence)>) -> StoreResult<Option<T>> { let _span = risunest_ir::span!("follow.generation_read_followed");
        for _ in 0..=MAX_REVISION_RETRIES {
            match read(self, previous) {
                Ok((value, fence)) if fence == previous.fence => return Ok(Some(value)),
                Ok(_) | Err(StoreError::Validation { .. }) => {}
                Err(error) => return Err(error),
            }
            let Some(next) = self.generation_follow(ticket, previous)? else { return Ok(None) };
            if next == *previous { return Ok(None); }
            *previous = next;
        }
        Err(StoreError::CommitBusy)
    }

    /// Whether the target still has a place for the reply, once the record follows it.
    pub(super) fn generation_keeps_place(&mut self, ticket: &Ticket, previous: &mut Record) -> StoreResult<bool> { let _span = risunest_ir::span!("follow.generation_keeps_place");
        Ok(self.generation_read_followed(ticket, previous, |store, record| store.generation_snapshot(&record.target, false))?.is_some())
    }
}
