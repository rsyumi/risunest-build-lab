//! How much of a conversation a send reads, and the reads at a lease.

use super::*;
use super::partial_rows::{is_partial, read_row, read_size, row_size};
use crate::asset_lists::SendAssets;
use crate::native_generation::{prepare::{cbs_stored_rows, older_rows}, root_defaults};

pub(crate) struct GenerationRoot {
    pub root: Value,
    pub assets: SendAssets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowUse { Explicit, Prompt }

/// The messages one send holds when its memory needs every message. This and the next limit leave out what no send reads.
pub(crate) const MAX_HISTORY_BYTES: usize = 32 * 1024 * 1024;
/// Past this size a send whose memory allows it reads the newest messages, back to what its context can take.
pub(crate) const COMPLETE_HISTORY_BYTES: usize = 16 * 1024 * 1024;
/// How many tokens such a send reads for each token of its context, as the option that skips older messages does.
pub(crate) const LONG_HISTORY_MULTIPLIER: f64 = 2.0;
/// How a send without a window reads a chat: whole up to `complete` stored bytes. Of a longer one it holds the newest messages
/// up to `tail` bytes and reads the others when something asks for them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HistoryPaging { pub complete: usize, pub tail: usize }
pub(crate) const HISTORY_PAGING: Option<HistoryPaging> = None;
/// A history admitted under the limit above is read again with room for the IDs and edits stored since. Its fence, not
/// this limit, says whether it is still the same.
pub(super) const RECORDED_HISTORY_BYTES: usize = 2 * MAX_HISTORY_BYTES;

#[derive(Clone, Copy)]
pub(super) enum HistoryRead<'a> {
    Metadata,
    Complete,
    Suffix(StoredWindow, &'a Fence),
    /// Through the message a Continue takes or the one before a streamed reply. Another writer's messages can follow.
    BeforeReply(&'a Record),
    AfterReply(&'a Record),
}

impl<'a> HistoryRead<'a> {
    pub(super) fn recorded(record: &'a Record) -> Self {
        if record.joined.is_some() && (continues(record) || record.stream_place.is_some() && record.checkpoint == 0) && record.preparation.as_ref()
            .is_some_and(|value| matches!(value.normalization, Normalization::Settled { .. })) { return Self::BeforeReply(record); }
        record.preparation.as_ref().and_then(|value| value.window)
            .map_or(Self::Complete, |window| Self::Suffix(window, &record.fence))
    }

    pub(super) fn window(self) -> Option<StoredWindow> {
        match self {
            Self::Suffix(window, _) => Some(window),
            Self::BeforeReply(record) | Self::AfterReply(record) => record.preparation.as_ref().and_then(|value| value.window),
            Self::Metadata | Self::Complete => None,
        }
    }

    pub(super) fn paged_count(&self, fence: &Fence) -> StoreResult<usize> {
        let total = usize::try_from(fence.count).map_err(|_| invalid("history-gap"))?;
        match *self {
            Self::BeforeReply(record) => {
                let index = usize::try_from(output_index(record)).map_err(|_| invalid("history-gap"))?;
                index.checked_add(usize::from(continues(record))).filter(|end| *end <= total).ok_or_else(|| invalid("stale-output"))
            }
            Self::AfterReply(record) => {
                let index = usize::try_from(output_index(record)).map_err(|_| invalid("history-gap"))?;
                if index >= total || record.reply_place.is_none() && record.joined.is_none() && index + 1 != total {
                    return Err(invalid("stale-output"));
                }
                Ok(total)
            }
            Self::Metadata => Ok(0),
            _ => Ok(total),
        }
    }
}

/// TypeScript has no such limit, so the user sees the error.
pub(super) fn history_error(error: GenerationError) -> GenerationError {
    match error {
        GenerationError::Store(error) if error == invalid("history-limit") => PreparationError::Invalid("limit:history".into()).into(),
        error => error,
    }
}

/// Whether a read ended because the messages are larger than its limit.
pub(crate) fn past_history_limit(error: &StoreError) -> bool { *error == invalid("history-limit") }

/// Whether the store reads `messages` back as a whole history, as a reservation requires of the stored one.
pub(crate) fn generation_history_fits(messages: &[Value]) -> bool {
    normalized_history_fits(messages, MAX_HISTORY_BYTES, |_, _| false).is_ok()
}

// Reserve room for both setup and the empty IDs that prompt history can fill after start.
pub(super) fn prepared_history_fits(history: &StoredHistory, max_bytes: usize) -> StoreResult<()> {
    let first = first_prompt_row(&history.messages);
    normalized_history_fits(&history.messages, max_bytes, |index, row| {
        history.window.is_some() || (index >= first && row["disabled"] != true)
    })
}

fn normalized_history_fits(messages: &[Value], max_bytes: usize, include_empty: impl Fn(usize, &Value) -> bool) -> StoreResult<()> {
    let mut bytes = 0usize;
    for (index, row) in messages.iter().enumerate() {
        bytes = bytes.saturating_add(row_size(row, include_empty(index, row))?);
        if bytes > max_bytes { return Err(invalid("history-limit")); }
    }
    Ok(())
}

/// The records whose texts a send evaluates.
pub(super) fn text_records(snapshot: &PreparationSnapshot) -> [&Value; 4] {
    [&snapshot.root, &snapshot.preset, &snapshot.history.character, &snapshot.history.conversation]
}

impl PersistentStore {
    pub(super) fn generation_snapshot(&mut self, target: &Target, history: bool) -> StoreResult<(StoredHistory, Fence)> {
        self.generation_snapshot_limited(target, history, MAX_HISTORY_BYTES)
    }

    #[cfg(test)]
    pub(super) fn generation_record_history(&mut self, record: &Record) -> StoreResult<(StoredHistory, Fence)> {
        self.generation_read_history(&record.target, HistoryRead::recorded(record), RECORDED_HISTORY_BYTES)
    }

    pub(super) fn generation_snapshot_limited(&mut self, target: &Target, history: bool, max_bytes: usize) -> StoreResult<(StoredHistory, Fence)> {
        if !history { return self.generation_history_on_lease(target, |store, lease| store.generation_fields_at_lease(target, &[], &[], lease)); }
        self.generation_read_history(target, HistoryRead::Complete, max_bytes)
    }

    pub(super) fn generation_read_history(&mut self, target: &Target, history: HistoryRead<'_>, max_bytes: usize) -> StoreResult<(StoredHistory, Fence)> {
        self.generation_history_on_lease(target, |store, lease| store.generation_snapshot_at_lease(target, history, &[], max_bytes, lease, None))
    }

    /// Transfer the exact read transaction only after the last query against this lease.
    pub(crate) fn generation_attach_history(&mut self, history: &mut StoredHistory, character_id: &str, conversation_id: &str,
        lease: &str, explicit: bool) -> StoreResult<()> {
        if history.lua_history.is_some() { return Err(invalid("shared-history")); }
        if (explicit || history.window.is_none()) && !history.messages.iter().any(is_partial) { return Ok(()); }
        if self.read_view(lease)?.1.revision != history.revision { return Err(invalid("stale-target")); }
        let start = history.offset();
        #[cfg(test)]
        BEFORE_LUA_HISTORY.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
        let reader = self.revision_leases.remove(lease).ok_or(StoreError::SnapshotReleased)?;
        history.lua_history = Some(LuaHistorySource::capture(reader, Some(Arc::clone(&self.history_facts)),
            character_id, conversation_id, start, Some(explicit)));
        Ok(())
    }

    /// The newest messages up to `end` that a send holds. The last one is there at any size, since a Continue and a stream go on from it.
    pub(super) fn generation_tail(&self, character_id: &str, conversation_id: &str, lease: &str, end: usize, max_bytes: usize)
        -> StoreResult<(usize, Vec<Value>)> {
        let tail = self.generation_bounded_tail(character_id, conversation_id, lease, end, max_bytes)?;
        if !tail.1.is_empty() || end == 0 { return Ok(tail); }
        Ok((end - 1, self.generation_read_rows(character_id, conversation_id, lease, end - 1..end, true, max_bytes)?))
    }

    /// The messages of a send without a window. The lease moves into the history, so this is the last read on it.
    pub(super) fn generation_paged_history(&mut self, snapshot: &mut PreparationSnapshot, target: &Target, read: HistoryRead<'_>, fence: &Fence,
        paging: HistoryPaging, max_bytes: usize, lease: &str) -> Result<(), GenerationError> {
        let (character, conversation) = (target.character_id.as_str(), target.conversation_id.as_str());
        let total = read.paged_count(fence)?;
        let (db, view) = self.read_view(lease)?;
        let bytes = super::super::query::message_bytes(db, &view.generation, character, conversation, 0..total as i64)?;
        if bytes <= paging.complete.min(max_bytes) || !crate::native_generation::service::pages_history(snapshot)? {
            let whole = names_stored_rows(text_records(snapshot));
            snapshot.history.messages = self.generation_rows_at_lease(target, read, fence, whole, max_bytes, lease)?;
            prepared_history_fits(&snapshot.history, max_bytes)?;
        } else {
            // The reply stays with what follows it.
            let end = match read { HistoryRead::AfterReply(record) => usize::try_from(output_index(record)).map_err(|_| invalid("history-gap"))?, _ => total };
            let (start, mut rows) = self.generation_tail(character, conversation, lease, end, max_bytes)?;
            if let HistoryRead::AfterReply(record) = read {
                rows.push(self.generation_verified_output_row(record, lease)?);
                rows.extend(self.generation_read_rows(character, conversation, lease, end + 1..total, true, max_bytes)?);
            }
            snapshot.history.window = Some(StoredWindow { start, ended_at_all_before: false });
            snapshot.history.messages = rows;
        }
        Ok(self.generation_attach_history(&mut snapshot.history, character, conversation, lease, false)?)
    }

    pub(super) fn generation_current_lease(&mut self, target: &Target) -> StoreResult<String> {
        let mut retries = 0;
        loop {
            if self.lww_binding_authority()? != target.binding_authority || self.library_identity()? != target.library_identity {
                return Err(invalid("stale-target"));
            }
            let revision = self.revision()?;
            #[cfg(test)]
            BEFORE_GENERATION_LEASE.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
            match self.acquire_revision(revision) {
                Ok(snapshot) => return Ok(snapshot.lease),
                Err(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => retries += 1,
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn generation_history_on_lease<T>(&mut self, target: &Target, read: impl FnOnce(&mut Self, &str) -> StoreResult<T>) -> StoreResult<T> {
        let lease = self.generation_current_lease(target)?;
        let result = read(self, &lease);
        let released = self.release_revision(&lease);
        match result { Ok(value) => { released?; Ok(value) }, Err(error) => { let _ = released; Err(error) } }
    }

}

/// [`PersistentStore::generation_read_rows`] over a view of the store.
pub(in crate::persistent_store) fn read_rows(db: &Connection, generation: &str, character_id: &str, conversation_id: &str,
    range: std::ops::Range<usize>, whole: bool, max_bytes: usize) -> StoreResult<Vec<Value>> {
    let count = range.end.checked_sub(range.start).ok_or_else(|| invalid("history-gap"))?;
    let rows = range.start as i64..range.end as i64;
    let visit = |visit: &mut dyn FnMut(i64, &str) -> StoreResult<bool>|
        super::super::query::visit_messages(db, generation, character_id, conversation_id, rows.clone(), false, visit);
    let stored = super::super::query::message_bytes(db, generation, character_id, conversation_id, rows.clone())?;
    if stored > max_bytes {
        let mut bytes = 0usize;
        visit(&mut |_, text| {
            bytes = bytes.saturating_add(read_size(text));
            if bytes > max_bytes { return Err(invalid("history-limit")); }
            Ok(true)
        })?;
    }
    let load = |whole: bool| -> StoreResult<Vec<Value>> {
        let mut messages = Vec::new();
        visit(&mut |index, text| {
            if index as usize != range.start + messages.len() { return Err(invalid("history-gap")); }
            messages.push(if whole || index as usize + 1 == range.end { serde_json::from_str(text)? } else { read_row(text, index)? });
            Ok(true)
        })?;
        if messages.len() != count { return Err(invalid("history-gap")); }
        Ok(messages)
    };
    let fits = stored <= max_bytes.max(MAX_HISTORY_BYTES);
    let messages = load(whole && fits)?;
    if fits && messages.iter().any(is_partial) && messages.iter().any(|row| row["data"].as_str().is_some_and(cbs_stored_rows)) {
        return load(true);
    }
    Ok(messages)
}

impl PersistentStore {
    pub(crate) fn generation_aux_messages(&mut self, character_id: &str, conversation_id: &str, revision: i64, whole: bool)
        -> Result<Vec<Value>, GenerationError> {
        self.generation_aux_messages_limited(character_id, conversation_id, revision, whole, MAX_HISTORY_BYTES)
    }

    pub(super) fn generation_aux_messages_limited(&mut self, character_id: &str, conversation_id: &str, revision: i64,
        whole: bool, max_bytes: usize) -> Result<Vec<Value>, GenerationError> {
        // Never combine a caller's captured settings with a newer chat, even after a concurrent write.
        let lease = self.acquire_revision(revision)?.lease;
        let result = self.read_conversation_metadata(character_id, conversation_id, Some(&lease)).and_then(|metadata| {
            let total = metadata.ok_or_else(|| invalid("missing-conversation"))?.value.total_messages;
            let count = usize::try_from(total).map_err(|_| invalid("history-gap"))?;
            self.generation_read_rows(character_id, conversation_id, &lease, 0..count, whole, max_bytes)
        });
        self.release_revision(&lease)?;
        result.map_err(|error| history_error(error.into()))
    }

    /// The messages in `range` as a send reads them: the last one whole, since a Continue and a reroll compare and write it, and the
    /// others without the fields nothing reads. `max_bytes` leaves those fields out for each of them. With `whole`, or when
    /// a message names a function that lists every field, all are whole while their stored text allows it.
    pub(crate) fn generation_read_rows(&self, character_id: &str, conversation_id: &str, lease: &str, range: std::ops::Range<usize>,
        whole: bool, max_bytes: usize) -> StoreResult<Vec<Value>> {
        let (db, read) = self.read_view(lease)?;
        if range.start == 0 && self.history_facts.exceeds(db, &read.generation, character_id, conversation_id, range.end, max_bytes)? {
            return Err(invalid("history-limit"));
        }
        read_rows(db, &read.generation, character_id, conversation_id, range, whole, max_bytes)
    }

    /// The messages in `range` whole. `max_bytes` counts all their text.
    pub(crate) fn generation_message_range(&self, character_id: &str, conversation_id: &str, lease: &str, range: std::ops::Range<usize>,
        max_bytes: usize) -> StoreResult<Vec<Value>> {
        let count = range.end.checked_sub(range.start).ok_or_else(|| invalid("history-gap"))?;
        let (db, read) = self.read_view(lease)?;
        let mut messages = Vec::new();
        let rows = range.start as i64..range.end as i64;
        if super::super::query::message_bytes(db, &read.generation, character_id, conversation_id, rows.clone())? > max_bytes {
            return Err(invalid("history-limit"));
        }
        super::super::query::visit_messages(db, &read.generation, character_id, conversation_id, rows, false, |index, text| -> StoreResult<bool> {
            if index as usize != range.start + messages.len() { return Err(invalid("history-gap")); }
            messages.push(serde_json::from_str(text)?);
            Ok(true)
        })?;
        if messages.len() != count { return Err(invalid("history-gap")); }
        Ok(messages)
    }

    /// The messages that get their missing ID before the send, whole and in stored order.
    pub(super) fn generation_vacant_rows(&mut self, target: &Target, mut history: StoredHistory) -> StoreResult<Vec<(usize, Value)>> {
        let Some(source) = history.lua_history.as_ref().filter(|source| source.paged_default()) else {
            self.generation_complete_vacant_rows(target, &mut history)?;
            let (offset, windowed) = (history.offset(), history.window.is_some());
            return Ok(history.messages.into_iter().enumerate().filter(|(_, row)| history_id_vacant(row, windowed))
                .map(|(index, row)| (offset + index, row)).collect());
        };
        source.with_history_db(|db| {
            let (mut rows, mut bytes) = (Vec::new(), 0);
            visit_vacant_history_indices(db, target, usize::MAX, |index| {
                for row in read_rows(db, &target.library_identity, &target.character_id, &target.conversation_id, index..index + 1, true, MAX_HISTORY_BYTES)? {
                    count_history_edit(&mut bytes, &row)?;
                    rows.push((index, row));
                }
                Ok(())
            })?;
            Ok(rows)
        })
    }

    // A message that gets its missing ID is written back, so it is read whole at the revision `history` was read at.
    fn generation_complete_vacant_rows(&mut self, target: &Target, history: &mut StoredHistory) -> StoreResult<()> {
        let windowed = history.window.is_some();
        let vacant = |row: &Value| is_partial(row) && history_id_vacant(row, windowed);
        if !history.messages.iter().any(vacant) { return Ok(()); }
        let lease = self.acquire_revision(history.revision)?.lease;
        let completed = self.read_view(&lease).and_then(|(db, read)| history.messages.iter_mut().filter(|row| vacant(row))
            .try_for_each(|row| complete_rows(db, &read.generation, &target.character_id, &target.conversation_id, std::slice::from_mut(row))));
        self.release_revision(&lease)?;
        completed
    }

    // The target's current fence and reroll record with the named character and conversation fields, without rows.
    pub(super) fn generation_fields_at_lease(&self, target: &Target, character: &[&'static str], conversation: &[&'static str], lease: &str)
        -> StoreResult<(StoredHistory, Fence)> {
        let (db, read) = self.read_view(lease)?;
        if read.generation != target.library_identity { return Err(invalid("stale-target")); }
        let names: Vec<_> = character.iter().copied().chain(["type"]).collect();
        let card = self.read_named_fields(FieldRecord::Character(&target.character_id), &names, Some(lease))?.ok_or_else(|| invalid("missing-character"))?;
        if card.get("type").and_then(Value::as_str) != Some("character") { return Err(invalid("unsupported-character")); }
        let names: Vec<String> = conversation.iter().copied().chain(["rerollRecovery"]).map(str::to_owned).collect();
        let selected = self.read_conversation_selection(&target.character_id, &target.conversation_id, &names, &[], Some(lease))?
            .ok_or_else(|| invalid("missing-conversation"))?;
        let fence = capture_fence(db, target, selected.total_messages)?;
        Ok((StoredHistory { lua_history: None, revision: read.revision, character: Value::Object(card), conversation: Value::Object(selected.fields),
            messages: Vec::new(), window: None }, fence))
    }

    fn generation_snapshot_at_lease(&self, target: &Target, history: HistoryRead<'_>, settings: &[&Value], max_bytes: usize, lease: &str, assets: Option<&mut SendAssets>)
        -> StoreResult<(StoredHistory, Fence)> {
        let (db, read) = self.read_view(lease)?;
        if read.generation != target.library_identity { return Err(invalid("stale-target")); }
        let mut character = match assets {
            Some(assets) => self.generation_character(&target.character_id, lease, assets)?,
            None => self.read_character(&target.character_id, Some(lease))?.map(|card| card.value),
        }.ok_or_else(|| invalid("missing-character"))?;
        if character.get("type").and_then(Value::as_str) != Some("character") { return Err(invalid("unsupported-character")); }
        let mut metadata = self.read_conversation_metadata(&target.character_id, &target.conversation_id, Some(lease))?
            .ok_or_else(|| invalid("missing-conversation"))?.value;
        root_defaults::load_lorebooks(&mut character, &mut metadata.conversation);
        let fence = capture_fence(db, target, metadata.total_messages)?;
        let whole = !matches!(history, HistoryRead::Metadata)
            && names_stored_rows(settings.iter().copied().chain([&character, &metadata.conversation]));
        let messages = self.generation_rows_at_lease(target, history, &fence, whole, max_bytes, lease)?;
        Ok((StoredHistory { lua_history: None, revision: read.revision, character, conversation: metadata.conversation, messages, window: history.window() }, fence))
    }

    // The rows `history` names, for records read on the same lease under `fence`. `whole` as `generation_read_rows` takes it.
    pub(super) fn generation_rows_at_lease(&self, target: &Target, history: HistoryRead<'_>, fence: &Fence, whole: bool, max_bytes: usize, lease: &str)
        -> StoreResult<Vec<Value>> {
        let mut messages = Vec::new();
        // A concurrent edit can move the absolute window past EOF or over the limit.
        // Return the changed fence to the caller before interpreting that obsolete range.
        if !matches!(history, HistoryRead::Metadata)
            && !matches!(history, HistoryRead::Suffix(_, expected) if expected != fence)
            && !matches!(history, HistoryRead::BeforeReply(record) | HistoryRead::AfterReply(record) if record.fence != *fence) {
            let total = history.paged_count(fence)?;
            let start = history.window().map_or(0, |window| window.start);
            // The owned output has its own byte limit. Keep the original limit on every other row.
            let end = match history {
                HistoryRead::AfterReply(record) => usize::try_from(output_index(record)).map_err(|_| invalid("history-gap"))?,
                _ => total,
            };
            messages = self.generation_read_rows(&target.character_id, &target.conversation_id, lease, start..end, whole, max_bytes)?;
            if let HistoryRead::AfterReply(record) = history {
                messages.push(self.generation_verified_output_row(record, lease)?);
                // An output trigger can leave messages after the reply.
                if end + 1 < total {
                    messages.extend(self.generation_read_rows(&target.character_id, &target.conversation_id, lease, end + 1..total, whole, max_bytes)?);
                }
            }
        }
        Ok(messages)
    }

    pub(super) fn generation_verified_output_row(&self, record: &Record, lease: &str) -> StoreResult<Value> {
        let row = self.generation_output_row(&record.target, output_index(record), lease)?;
        if row["chatId"].as_str() != Some(output_message_id(record))
            || row["data"].as_str().is_none_or(|text| text.len() > MAX_OUTPUT_BYTES
                || record.joined.is_none() && record.output_hash.as_deref() != Some(&risunest_sync_wire::hash(text.as_bytes()))) {
            return Err(invalid("stale-output"));
        }
        Ok(row)
    }

    #[cfg(test)]
    pub(crate) fn generation_preparation_snapshot(&mut self, intent: &OllamaIntent) -> StoreResult<PreparationSnapshot> {
        self.generation_on_reservation_lease(intent, |store, lease, root, preset|
            store.generation_preparation_with_records(intent, lease, HistoryRead::Complete, MAX_HISTORY_BYTES, root, preset))
            .map(|(snapshot, _)| snapshot)
    }

    fn generation_on_reservation_lease<T, E: From<StoreError>>(&mut self, intent: &OllamaIntent,
        read: impl FnOnce(&mut Self, &str, GenerationRoot, Value) -> Result<T, E>,
    ) -> Result<T, E> {
        let target = &intent.target;
        if target.character_id.is_empty() || target.conversation_id.is_empty() || target.character_id.len() > 512 || target.conversation_id.len() > 512 {
            return Err(invalid("invalid-target").into());
        }
        if intent.effective_preset_id.is_empty() || intent.effective_preset_id.len() > 512 {
            return Err(invalid("invalid-preset").into());
        }
        if self.lww_binding_authority()? != target.binding_authority || self.library_identity()? != target.library_identity {
            return Err(invalid("stale-target").into());
        }
        let lease = self.acquire_revision(target.expected_revision)?.lease;
        let result = (|| {
            let (root, preset) = self.generation_bound_provider_records(intent, &lease)?;
            read(self, &lease, root, preset)
        })();
        let released = self.release_revision(&lease);
        match result { Ok(value) => { released?; Ok(value) }, Err(error) => Err(error) }
    }

    pub(super) fn generation_reservation_snapshot(&mut self, intent: &OllamaIntent, max_bytes: usize)
        -> Result<(PreparationSnapshot, Fence, Option<HypaV3WindowRecord>), GenerationError>
    {
        let selected_total = intent.host.as_ref().and_then(|host| host.summary_aware_total)
            .filter(|_| intent.mode.is_ordinary() && intent.history_window.is_none());
        self.generation_send_snapshot(intent, max_bytes, selected_total)
    }

    pub(super) fn generation_send_snapshot(&mut self, intent: &OllamaIntent, max_bytes: usize, selected_total: Option<usize>)
        -> Result<(PreparationSnapshot, Fence, Option<HypaV3WindowRecord>), GenerationError>
    {
        use crate::native_generation::service::{history_window_selector, plan_hypa_v3_window, precheck_provider};

        if intent.history_window.is_some_and(|request| !request.multiplier.is_finite() || request.multiplier < 1.0) {
            return Err(invalid("history-window-multiplier").into());
        }
        self.generation_on_reservation_lease(intent, |store, lease, root, preset| {
            precheck_provider(&root.root, &preset, intent.mode, intent.host.as_ref())?;
            let (mut snapshot, fence) = store.generation_preparation_with_records(intent, lease, HistoryRead::Metadata, max_bytes, root, preset)?;
            let total = usize::try_from(fence.count).map_err(|_| invalid("history-gap"))?;
            let whole = names_stored_rows(text_records(&snapshot));
            if intent.history_window.is_none() {
                let complete_bytes = max_bytes.min(COMPLETE_HISTORY_BYTES);
                let boundary = if selected_total == Some(total) && snapshot.history.conversation["rerollRecovery"].is_null() {
                    store.generation_hypa_v3_boundary(&intent.target, lease, total, &mut snapshot)?
                } else { None };
                if boundary.is_some() || store.history_paging.is_none() {
                    let read = snapshot.history.window.map_or(HistoryRead::Complete, |window| HistoryRead::Suffix(window, &fence));
                    match store.generation_rows_at_lease(&intent.target, read, &fence, whole, complete_bytes, lease) {
                        Ok(messages) => snapshot.history.messages = messages,
                        Err(error) if error != invalid("history-limit") => return Err(error.into()),
                        Err(_) => {}
                    }
                    if snapshot.history.total() == total && prepared_history_fits(&snapshot.history, complete_bytes).is_ok() {
                        if store.history_paging.is_some() {
                            store.generation_attach_history(&mut snapshot.history, &intent.target.character_id, &intent.target.conversation_id, lease, true)?;
                        }
                        return Ok((snapshot, fence, boundary));
                    }
                }
                snapshot.history.messages = Vec::new();
                snapshot.history.window = None;
                snapshot.hypa_v3_window = None;
                if let Some(paging) = store.history_paging {
                    store.generation_paged_history(&mut snapshot, &intent.target, HistoryRead::Complete, &fence, paging, max_bytes, lease)?;
                    return Ok((snapshot, fence, None));
                }
                // Read what the context can take, unless the memory needs every message.
            }
            let multiplier = intent.history_window.map_or(LONG_HISTORY_MULTIPLIER, |request| request.multiplier);
            let Some((mut selector, counter, settings)) = history_window_selector(&snapshot, total, multiplier)? else {
                snapshot.history.messages = store.generation_rows_at_lease(&intent.target, HistoryRead::Complete, &fence, whole, max_bytes, lease)?;
                prepared_history_fits(&snapshot.history, max_bytes)?;
                return Ok((snapshot, fence, None));
            };
            let hypa_v3_window = if let Some(settings) = settings {
                let memos = store.generation_hypa_v3_memos(&intent.target, lease, total)?;
                let plan = plan_hypa_v3_window(&snapshot, memos, settings.preserve_orphaned_memory)?;
                if let Some(index) = plan.extend_to { selector.extend_to(index); }
                snapshot.hypa_v3_window = Some(PreparedHypaV3Window { effective_memos: plan.effective_memos, greeting: plan.greeting, boundary_memo: None });
                Some(HypaV3WindowRecord {
                    summary: store.generation_hypa_v3_summary_fence(&intent.target, lease)?,
                    boundary_sources: None,
                    preserve_orphaned_memory: settings.preserve_orphaned_memory,
                    query_chat_count_bits: settings.query_chat_count.to_bits(),
                    max_context_bits: settings.max_context.to_bits(),
                })
            } else { None };
            store.generation_read_window(&mut snapshot, &intent.target.character_id, &intent.target.conversation_id, lease, total,
                selector, counter, if intent.history_window.is_none() { WindowUse::Prompt } else { WindowUse::Explicit }, max_bytes)?;
            if snapshot.history.window.is_none() {
                snapshot.hypa_v3_window = None;
                return Ok((snapshot, fence, None));
            }
            if store.history_paging.is_some() {
                store.generation_attach_history(&mut snapshot.history, &intent.target.character_id, &intent.target.conversation_id, lease, true)?;
            }
            Ok((snapshot, fence, hypa_v3_window))
        })
    }

    /// An automatic window can expose the older rows to read-only Lua without preparing them.
    /// The user's explicit window always hides its prefix, even from scripts.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn generation_read_window(&mut self, snapshot: &mut PreparationSnapshot, character_id: &str, conversation_id: &str, lease: &str,
        total: usize, selector: risunest_records::history_window::Selector, counter: crate::native_tokenizer::GenerationCounter,
        usage: WindowUse, max_bytes: usize) -> Result<(), GenerationError> {
        let (window, messages) = self.generation_walk_history(character_id, conversation_id, lease, selector, counter, max_bytes)?;
        snapshot.history.window = Some(window);
        snapshot.history.messages = messages;
        if snapshot.history.total() != total { return Err(invalid("history-gap").into()); }
        let stored = names_stored_rows(text_records(snapshot));
        let mut defer = false;
        if usage != WindowUse::Explicit && window.start > 0 {
            let older = older_rows(snapshot, total, true)?;
            defer = older.defer_lua && older.start >= window.start;
            if defer {
                let (db, read) = self.read_view(lease)?;
                if let Some(facts) = self.history_facts.load(db, &read.generation, character_id, conversation_id, total)? {
                    defer = facts.can_defer(window.start);
                } else {
                    query::visit_messages::<StoreError>(db, &read.generation, character_id, conversation_id, 0..window.start as i64, false,
                        |_, text| {
                            defer = !super::partial_rows::needs_preparation(text);
                            Ok(defer)
                        })?;
                }
            }
            if !defer && (older.start < window.start || older.defer_lua) {
                match self.generation_read_rows(character_id, conversation_id, lease, 0..total, stored, max_bytes) {
                    Ok(messages) => {
                        let messages = std::mem::replace(&mut snapshot.history.messages, messages);
                        snapshot.history.window = None;
                        if prepared_history_fits(&snapshot.history, max_bytes).is_ok() { return Ok(()); }
                        snapshot.history.window = Some(window);
                        snapshot.history.messages = messages;
                    }
                    Err(error) if error != invalid("history-limit") => return Err(error.into()),
                    Err(_) => {}
                }
                if older.lua { return Err(invalid("history-limit").into()); }
            }
        }
        let messages = &snapshot.history.messages;
        if messages.iter().any(is_partial) && (stored || messages.iter().any(|row| row["data"].as_str().is_some_and(cbs_stored_rows))) {
            snapshot.history.messages = self.generation_read_rows(character_id, conversation_id, lease, window.start..total, true, max_bytes)?;
        }
        if defer {
            snapshot.history.lua_history = Some(self.take_lua_history_source(character_id, conversation_id, lease, window.start)?);
        }
        Ok(())
    }

    fn generation_hypa_v3_boundary(&self, target: &Target, lease: &str, total: usize, snapshot: &mut PreparationSnapshot)
        -> Result<Option<HypaV3WindowRecord>, GenerationError>
    {
        use crate::native_generation::service::{hypa_v3_boundary_settings, hypa_v3_boundary_sources, plan_hypa_v3_boundary};

        let Some(settings) = hypa_v3_boundary_settings(snapshot)? else { return Ok(None) };
        let Some(memos) = self.generation_try_hypa_v3_memos(target, lease, total, true)? else { return Ok(None) };
        let Some((start, prepared)) = plan_hypa_v3_boundary(snapshot, memos, settings)? else { return Ok(None) };
        let sources = hypa_v3_boundary_sources(snapshot)?;
        snapshot.history.window = Some(StoredWindow { start, ended_at_all_before: false });
        snapshot.hypa_v3_window = Some(prepared);
        Ok(Some(HypaV3WindowRecord {
            summary: self.generation_hypa_v3_summary_fence(target, lease)?,
            boundary_sources: Some(sources),
            preserve_orphaned_memory: settings.preserve_orphaned_memory,
            query_chat_count_bits: settings.query_chat_count.to_bits(),
            max_context_bits: settings.max_context.to_bits(),
        }))
    }

    pub(super) fn generation_walk_history(&self, character_id: &str, conversation_id: &str, lease: &str, mut selector: risunest_records::history_window::Selector,
        counter: crate::native_tokenizer::GenerationCounter, max_bytes: usize) -> Result<(StoredWindow, Vec<Value>), GenerationError> {
        use crate::native_generation::service::history_window_row;
        use risunest_records::history_window::PAGE_SIZE;

        let (db, read) = self.read_view(lease)?;
        let mut messages = Vec::new();
        let mut bytes = 0usize;
        while let Some(last) = selector.next() {
            let end = last + 1;
            let start = end.saturating_sub(PAGE_SIZE);
            let mut full = false;
            super::super::query::visit_messages(db, &read.generation, character_id, conversation_id,
                start as i64..end as i64, true, |index, text| -> Result<bool, GenerationError> {
                    if Some(index as usize) != selector.next() { return Err(invalid("history-gap").into()); }
                    let row = if messages.is_empty() { serde_json::from_str(text).map_err(StoreError::from)? } else { read_row(text, index)? };
                    bytes = bytes.saturating_add(row_size(&row, true)?);
                    if bytes > max_bytes {
                        // The rows a summary does not cover yet have to be read.
                        if messages.is_empty() || !selector.leave_older_rows() { return Err(invalid("history-limit").into()); }
                        full = true;
                        return Ok(false);
                    }
                    history_window_row(&row, &mut selector, &counter)?;
                    messages.push(row);
                    Ok(selector.next().is_some())
                })?;
            if !full && selector.next().is_some_and(|next| next >= start) { return Err(invalid("history-gap").into()); }
        }
        messages.reverse();
        let selection = selector.finish();
        Ok((StoredWindow { start: selection.start, ended_at_all_before: selection.ended_at_all_before }, messages))
    }

    pub(super) fn generation_hypa_v3_summary_fence(&self, target: &Target, lease: &str) -> StoreResult<Option<UnitFence>> {
        let (db, _) = self.read_view(lease)?;
        unit_fence(db, &["conversation", &target.character_id, &target.conversation_id, "hypaV3Data"])
    }

    pub(super) fn generation_hypa_v3_memos(&self, target: &Target, lease: &str, total: usize)
        -> StoreResult<risunest_memory::hypa_v3::HistoryWindowMemos>
    {
        self.generation_try_hypa_v3_memos(target, lease, total, false)?.ok_or_else(|| invalid("history-gap"))
    }

    fn generation_try_hypa_v3_memos(&self, target: &Target, lease: &str, total: usize, check_boundary: bool)
        -> StoreResult<Option<risunest_memory::hypa_v3::HistoryWindowMemos>>
    {
        let (db, read) = self.read_view(lease)?;
        if let Some(facts) = self.history_facts.load(db, &read.generation, &target.character_id, &target.conversation_id, total)? {
            return Ok(facts.memos(check_boundary));
        }
        let mut memos = risunest_memory::hypa_v3::HistoryWindowMemos::default();
        let mut ids = std::collections::HashSet::new();
        let mut start = 0;
        while start < total {
            let limit = (total - start).min(super::CONVERSATION_RANGE_MAX_LIMIT as usize);
            let page = self.read_conversation_message_metadata_window(&ConversationWindowQuery {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                start_index: Some(start as i64), limit: Some(limit as i64), anchor_message_id: None,
                anchor_occurrence: None, before: None, after: None, skip_parser_work: Some(!check_boundary),
            }, Some(lease))?.ok_or_else(|| invalid("missing-conversation"))?.value;
            if page.total_messages != total as i64 || page.start_index != start as i64 || page.messages.len() != limit {
                return Err(invalid("history-gap"));
            }
            for (offset, row) in page.messages.into_iter().enumerate() {
                let index = start + offset;
                // The boundary proof covers disabled rows too. A later normalization cannot assign IDs to the skipped prefix.
                if check_boundary {
                    let Some(id) = &row.chat_id else { return Ok(None) };
                    if !row.parser_inert || id.is_empty() || id == "NewChat" || !ids.insert(id.clone()) {
                        return Ok(None);
                    }
                }
                match row.disabled {
                    Some(Value::String(marker)) if marker == "allBefore" => {
                        if check_boundary { return Ok(None); }
                        memos.reset(index);
                    }
                    Some(Value::Bool(true)) => {}
                    _ => if let Some(id) = row.chat_id { memos.push(index, id); },
                }
            }
            start += limit;
        }
        Ok(Some(memos))
    }

    #[cfg(test)]
    pub(super) fn generation_preparation_at_lease(&self, intent: &OllamaIntent, lease: &str) -> StoreResult<PreparationSnapshot> {
        self.generation_preparation_with_fence(intent, lease, HistoryRead::Complete, MAX_HISTORY_BYTES).map(|(snapshot, _)| snapshot)
    }

    pub(super) fn generation_bound_provider_records(&self, intent: &OllamaIntent, lease: &str) -> StoreResult<(GenerationRoot, Value)> {
        let root = self.generation_root_for_intent(intent, lease)?;
        let preset = self.read_preset(&intent.effective_preset_id, Some(lease))?
            .ok_or_else(|| invalid("missing-preset"))?.value;
        Ok((root, preset))
    }

    // A reply is processed with the settings of its moment, as on the page. A send that used the GUI selection follows
    // it, and a deleted preset leaves the selected one, so no settings change can drop the reply.
    pub(super) fn generation_response_records(&self, intent: &OllamaIntent, followed: Option<&str>, lease: &str) -> StoreResult<(GenerationRoot, Value)> {
        let root = self.generation_root_for_intent(intent, lease)?;
        let selected = self.generation_selected_preset_at_lease(&root.root, lease)?;
        let live = followed.and(selected.as_deref()).filter(|id| Some(*id) != followed);
        for id in [live, Some(intent.effective_preset_id.as_str()), selected.as_deref()].into_iter().flatten() {
            if let Some(preset) = self.read_preset(id, Some(lease))? { return Ok((root, preset.value)); }
        }
        Err(invalid("missing-preset"))
    }

    pub(super) fn generation_preparation_with_fence(&self, intent: &OllamaIntent, lease: &str, history: HistoryRead<'_>, max_bytes: usize) -> StoreResult<(PreparationSnapshot, Fence)> {
        let (root, preset) = self.generation_bound_provider_records(intent, lease)?;
        self.generation_preparation_with_records(intent, lease, history, max_bytes, root, preset)
    }

    pub(super) fn generation_preparation_with_records(&self, intent: &OllamaIntent, lease: &str, history: HistoryRead<'_>, max_bytes: usize,
        records: GenerationRoot, preset: Value) -> StoreResult<(PreparationSnapshot, Fence)>
    {
        let GenerationRoot { root, mut assets } = records;
        let (history, fence) = self.generation_snapshot_at_lease(&intent.target, history, &[&root, &preset], max_bytes, lease, Some(&mut assets))?;
        let selected_preset_id = self.generation_selected_preset_at_lease(&root, lease)?;
        Ok((PreparationSnapshot { assets, history, root, preset, mode: intent.mode, streaming: None, defer_streaming_display: None, selected_preset_id, host: intent.host.clone(),
            scratch_root: Some(crate::native_generation::prepared_history::ScratchRoot::new(self.repository_root())),
            hypa_v3_window: None, record_units: None }, fence))
    }

    fn generation_root_for_intent(&self, intent: &OllamaIntent, lease: &str) -> StoreResult<GenerationRoot> {
        self.generation_root_at_lease(intent.host.as_ref().is_none_or(|host| host.plugins.is_none()), lease)
    }

    /// The root for a preparation, with the defaults a load gives it. Prompts, scripts and providers read most of its
    /// settings by name, so only the stored plugins with their code are left out, unless no page reported its own.
    pub(crate) fn generation_root_at_lease(&self, plugins: bool, lease: &str) -> StoreResult<GenerationRoot> {
        let (db, read) = self.read_view(lease)?;
        let fields = super::root_store::read_fields(db, &read.generation)?;
        let mut assets = SendAssets::default();
        // A root kept as one text has no field rows.
        let mut root = if fields.is_empty() { self.read_root(Some(lease))?.value } else {
            let mut projected = Vec::new();
            let mut names = Vec::new();
            for field in &fields {
                let name = field.name.as_str();
                if name == "account" || (!plugins && name == "plugins") { continue; }
                if matches!(name, "modules" | "personas") {
                    if let Some(value) = self.generation_collection(db, &read.generation, name, &mut assets)? {
                        projected.push((names.len() + projected.len(), name, value));
                        continue;
                    }
                }
                names.push(name);
            }
            let mut root = super::query::read_root_fields(db, &read.generation, &names)?;
            for (index, name, value) in projected { root.shift_insert(index, name.to_owned(), value); }
            Value::Object(root)
        };
        if let Some(root) = root.as_object_mut() { root_defaults::fill(root); }
        Ok(GenerationRoot { root, assets })
    }

    pub(crate) fn generation_selected_preset_at_lease(&self, root: &Value, lease: &str) -> StoreResult<Option<String>> {
        // Resolve the GUI selection using the same ID/index/default rules as working-set export.
        let presets = self.query_presets(Some(lease))?.items;
        let selected = match root.get("botPresetsId") {
            Some(Value::String(id)) => presets.iter().position(|preset| preset.id == *id).unwrap_or(0),
            selection => selection.and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok()).unwrap_or(0),
        };
        Ok(presets.get(selected).map(|preset| preset.id.clone()))
    }
}
