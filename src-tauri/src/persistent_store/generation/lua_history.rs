//! Immutable message views backed by a captured revision and bounded resident overrides.

use super::{history_facts::{self, row_span}, invalid, partial_rows::{read_row, read_size}, query, PersistentStore, StoreResult, MAX_HISTORY_BYTES};
use super::super::{checkpoint_after_detached_release, script_access::owned_value_bytes, snapshot::{ActiveReaderRegistry, RevisionReadLease}};
use super::partial_rows::{is_partial, projected_fields, PARTIAL, READ_FIELDS};
use crate::native_generation::{operation::history_value, prepared_history::{Handle, Scratch}};
use risunest_ir::{Budget, Text, Value as Ir, budget::{Charge, OwnedVec}, history::{HistoryMask, HistoryRef, HistorySource, HistorySpan, Projection},
    json::parse_json, stage::StageError};
use risunest_memory::hypa_v3::EffectiveMemos;
use serde_json::Value;
use std::{collections::BTreeMap, fmt, path::PathBuf, sync::{Arc, Mutex, MutexGuard, PoisonError}};

const PAGE_ROWS: usize = 32;
const PAGE_BYTES: usize = 256 * 1024;

/// All listeners see the same revision, including a script suspended while its owner refreshes the view.
#[derive(Clone)]
pub(crate) struct LuaHistorySource(Arc<Mutex<Reader>>, PreviewIds);

type PreviewIds = Arc<BTreeMap<usize, String>>;

impl fmt::Debug for LuaHistorySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.debug_struct("LuaHistorySource").finish_non_exhaustive() }
}

struct Reader {
    origin: Arc<Origin>,
    end: usize,
    page_start: usize,
    page: Vec<Arc<Value>>,
}

/// The messages that the store of a test, named by its database, reads by their place, and one that it cannot read.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RowReads { pub read: std::collections::BTreeSet<usize>, pub refused: Option<usize> }
#[cfg(test)]
pub(crate) static ROW_READS: Mutex<std::collections::BTreeMap<PathBuf, RowReads>> = Mutex::new(std::collections::BTreeMap::new());

struct Origin {
    character_id: String,
    conversation_id: String,
    generation: String,
    explicit: bool,
    paged_default: bool,
    facts: Option<Arc<history_facts::Cache>>,
    store: Mutex<Storage>,
}

enum Storage {
    Live {
        lease: RevisionReadLease,
        // Drop after the lease so this transaction no longer keeps the WAL pinned.
        _release: AfterLease,
        through: usize,
        /// What the pages of this revision say about their rows, once a reader asked for a range.
        facts: Option<Option<history_facts::Snapshot>>,
    },
    Saved(Frozen),
    Released,
}

struct Frozen {
    start: usize,
    scratch: Scratch,
    rows: OwnedVec<FrozenRow>,
    fields: OwnedVec<FrozenField>,
}

struct FrozenRow {
    handle: Handle,
    length: usize,
    fields: Option<std::ops::Range<usize>>,
}

struct AfterLease {
    database: Option<PathBuf>,
    readers: Arc<ActiveReaderRegistry>,
}

impl Drop for AfterLease {
    fn drop(&mut self) {
        if self.readers.active_count() != 0 { return; }
        if let Some(path) = self.database.as_ref().filter(|path| path.is_file()) {
            let _ = checkpoint_after_detached_release(path, &self.readers);
        }
    }
}

impl PersistentStore {
    #[cfg(test)]
    pub(crate) fn active_revision_readers(&self) -> usize { self.active_readers.active_count() }

    /// Transfer the transaction after the last suffix read. Reopening it could race a commit on another connection.
    pub(super) fn take_lua_history_source(&mut self, character_id: &str, conversation_id: &str, lease: &str, end: usize)
        -> StoreResult<LuaHistorySource> {
        #[cfg(test)]
        super::BEFORE_LUA_HISTORY.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
        let reader = self.revision_leases.remove(lease).ok_or(super::StoreError::SnapshotReleased)?;
        Ok(LuaHistorySource::capture(reader, None, character_id, conversation_id, end, None))
    }

    /// A recent resident tail is optional. An oversized last body must not prevent a small indexed read.
    pub(crate) fn generation_bounded_tail(&self, character_id: &str, conversation_id: &str, lease: &str, total: usize,
        max_bytes: usize) -> StoreResult<(usize, Vec<Value>)> {
        let (db, target) = self.read_view(lease)?;
        let mut rows = Vec::new();
        let mut remaining = self.history_paging.map_or(PAGE_BYTES, |paging| paging.tail).min(max_bytes);
        let start = total.saturating_sub(PAGE_ROWS);
        let end = i64::try_from(total).map_err(|_| invalid("history-gap"))?;
        query::visit_messages(db, &target.generation, character_id, conversation_id, start as i64..end, true, |position, text| {
            if position != end - 1 - rows.len() as i64 { return Err(invalid("history-gap")); }
            if text.len() > remaining { return Ok(false); }
            let row = serde_json::from_str(text)?;
            let Some(next) = remaining.checked_sub(owned_value_bytes(&row).max(text.len())) else { return Ok(false) };
            rows.push(row);
            remaining = next;
            Ok(true)
        })?;
        rows.reverse();
        Ok((total - rows.len(), rows))
    }
}

impl LuaHistorySource {
    pub(in crate::persistent_store) fn capture(lease: RevisionReadLease, facts: Option<Arc<history_facts::Cache>>, character_id: &str,
        conversation_id: &str, end: usize, explicit: Option<bool>) -> Self {
        let release = AfterLease { database: lease.connection.path().map(PathBuf::from), readers: lease.active_readers() };
        let origin = Arc::new(Origin {
            character_id: character_id.to_owned(), conversation_id: conversation_id.to_owned(),
            explicit: explicit == Some(true), paged_default: explicit == Some(false),
            generation: lease.target.generation.clone(), facts,
            store: Mutex::new(Storage::Live { lease, _release: release, through: end, facts: None }),
        });
        Self(Arc::new(Mutex::new(Reader {
            origin, end, page_start: 0, page: Vec::new(),
        })), PreviewIds::default())
    }

    fn reader(&self) -> MutexGuard<'_, Reader> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }

    pub(crate) fn len(&self) -> usize { self.reader().end }

    pub(crate) fn explicit(&self) -> bool { self.reader().origin.explicit }

    pub(crate) fn paged_default(&self) -> bool { self.reader().origin.paged_default }

    /// Only for store queries against this captured revision. Release the guard before entering a stage.
    pub(super) fn with_history_db<R>(&self, read: impl FnOnce(&rusqlite::Connection) -> StoreResult<R>) -> StoreResult<R> {
        let origin = self.reader().origin.clone();
        let storage = origin.storage();
        let Storage::Live { lease, .. } = &*storage else { return Err(super::StoreError::SnapshotReleased) };
        read(&lease.connection)
    }

    /// Only missing and null IDs in the prefix. A prior fork must keep seeing its own assignments.
    pub(super) fn set_preview_ids(&mut self, ids: BTreeMap<usize, String>) { self.1 = Arc::new(ids); }

    /// What the operation reserves for them.
    pub(crate) fn preview_id_bytes(&self) -> usize { self.1.len().saturating_mul(std::mem::size_of::<(usize, String)>() + 36) }

    /// The stored messages by ID, for the memory of a send that reads them in pages.
    pub(crate) fn memo_index(&self) -> Option<Arc<dyn EffectiveMemos>> {
        let origin = self.reader().origin.clone();
        if !origin.paged_default { return None; }
        origin.facts(true, |facts| Arc::new(facts.memo_index()) as _)
    }

    pub(crate) fn source(&self, rows: &[Value], b: &Budget) -> Result<HistoryRef, risunest_ir::Error> {
        let reader = self.reader();
        let (origin, end) = (reader.origin.clone(), reader.end);
        drop(reader);
        let floor = if origin.explicit { end } else { 0 };
        Original::capture(Some(origin), self.1.clone(), floor, end, rows, b)
    }

    pub(crate) fn resident(start: usize, rows: &[Value], b: &Budget) -> Result<HistoryRef, risunest_ir::Error> {
        Original::capture(None, PreviewIds::default(), start, start, rows, b)
    }

    pub(crate) fn detach(&self, rows: &[Value], b: &Budget) -> Result<(), StageError> {
        let reader = self.reader();
        let (origin, end) = (reader.origin.clone(), reader.end);
        drop(reader);
        let mut through = end;
        for row in rows {
            b.work(1)?;
            if let Some(index) = partial_index(row) { through = through.max(index.checked_add(1).ok_or_else(gap)?); }
        }
        origin.detach(if origin.explicit { end } else { 0 }, through, b)
    }

    /// Closes the reader of a revision that a newer one replaced. A message still asked of it is an error.
    pub(crate) fn release(&self) {
        let origin = self.reader().origin.clone();
        let previous = std::mem::replace(&mut *origin.storage(), Storage::Released);
        drop(previous);
    }

    pub(crate) fn row_masked(&self, index: usize, omit: HistoryMask) -> StoreResult<Value> {
        if omit == HistoryMask::default() { return self.row(index).map(|row| (*row).clone()); }
        let reader = self.reader();
        if index >= reader.end || reader.origin.explicit { return Err(invalid("history-gap")); }
        let origin = &reader.origin;
        let storage = origin.storage();
        let Storage::Live { lease, .. } = &*storage else { return Err(super::StoreError::SnapshotReleased) };
        let mut row = None;
        let at = i64::try_from(index).map_err(|_| invalid("history-gap"))?;
        query::visit_messages::<super::StoreError>(&lease.connection, &origin.generation, &origin.character_id, &origin.conversation_id,
            at..at.checked_add(1).ok_or_else(|| invalid("history-gap"))?, false, |position, text| {
                if position == at {
                    row = Some(super::partial_rows::read_masked_row(text, position, |key| masked(key, omit))?);
                }
                Ok(false)
            })?;
        let mut row = row.ok_or_else(|| invalid("history-gap"))?;
        if let Some(id) = self.1.get(&index) {
            row["chatId"] = if omit.chat_id { Value::Null } else { Value::String(id.clone()) };
        }
        Ok(row)
    }

    pub(crate) fn id_at(&self, absolute: usize) -> StoreResult<Option<String>> {
        let reader = self.reader();
        let origin = &reader.origin;
        if origin.explicit || absolute >= reader.end { return Err(invalid("history-gap")); }
        let storage = origin.storage();
        let Storage::Live { lease, .. } = &*storage else { return Err(super::StoreError::SnapshotReleased) };
        if let Some(id) = self.1.get(&absolute) { return Ok(Some(id.clone())); }
        let mut read = lease.connection.prepare_cached(
            "SELECT message_id FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3 AND message_index = ?4")?;
        Ok(read.query_row(rusqlite::params![origin.generation, origin.character_id, origin.conversation_id, absolute as i64], |row| row.get(0))?)
    }

    pub(crate) fn row(&self, index: usize) -> StoreResult<Arc<Value>> {
        let mut row = self.reader().row(index, MAX_HISTORY_BYTES)?;
        if let Some(id) = self.1.get(&index) { Arc::make_mut(&mut row)["chatId"] = Value::String(id.clone()); }
        Ok(row)
    }
}

impl Reader {
    fn row(&mut self, index: usize, max_bytes: usize) -> StoreResult<Arc<Value>> {
        if index >= self.end || self.origin.explicit { return Err(invalid("history-gap")); }
        let store = self.origin.storage();
        let Storage::Live { lease, .. } = &*store else { return Err(super::StoreError::SnapshotReleased) };
        if let Some(row) = index.checked_sub(self.page_start).and_then(|at| self.page.get(at)) { return Ok(row.clone()); }
        let db = &lease.connection;
        let generation = &self.origin.generation;
        let start = index - index % PAGE_ROWS;
        let end = self.end.min(start.saturating_add(PAGE_ROWS));
        // The size query reads no message bodies. A large neighbour must not make a small read expensive or fail.
        let bytes = query::message_bytes(db, generation, &self.origin.character_id, &self.origin.conversation_id, start as i64..end as i64)?;
        let range = if bytes <= PAGE_BYTES.min(max_bytes) { start..end } else { index..index + 1 };
        let mut page = Vec::with_capacity(range.len());
        query::visit_messages(db, generation, &self.origin.character_id, &self.origin.conversation_id, range.start as i64..range.end as i64, false,
            |position, text| {
                if position as usize != range.start + page.len() { return Err(invalid("history-gap")); }
                if text.len() > max_bytes && read_size(text) > max_bytes { return Err(invalid("history-limit")); }
                page.push(Arc::new(read_row(text, position)?));
                Ok(true)
            })?;
        if page.len() != range.len() { return Err(invalid("history-gap")); }
        let row = page[index - range.start].clone();
        // A page that fits on disk can exceed the decoded budget. Keep the contiguous
        // rows around this read instead of decoding all of them again on every step.
        let mut bytes = page.iter().map(|row| owned_value_bytes(row)).sum::<usize>();
        let (mut first, mut last) = (0, page.len());
        let at = index - range.start;
        while bytes > PAGE_BYTES && last - first > 1 {
            if at - first >= last - 1 - at {
                bytes -= owned_value_bytes(&page[first]);
                first += 1;
            } else {
                last -= 1;
                bytes -= owned_value_bytes(&page[last]);
            }
        }
        if bytes <= PAGE_BYTES {
            page.truncate(last);
            page.drain(..first);
            self.page_start = range.start + first;
            self.page = page;
        }
        Ok(row)
    }
}

struct Original {
    origin: Option<Arc<Origin>>,
    ids: PreviewIds,
    floor: usize,
    start: usize,
    rows: Vec<Value>,
    _hold: Charge,
}

impl fmt::Debug for Original {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.debug_struct("Original").finish_non_exhaustive() }
}

fn gap() -> StageError { StageError::Invalid("history-gap".into()) }

fn partial_index(row: &Value) -> Option<usize> {
    row.get(PARTIAL)?.as_u64().and_then(|index| usize::try_from(index).ok())
}

impl Original {
    fn capture(origin: Option<Arc<Origin>>, ids: PreviewIds, floor: usize, start: usize, rows: &[Value], b: &Budget)
        -> Result<HistoryRef, risunest_ir::Error> {
        use risunest_ir::Error;
        let mut bytes = std::mem::size_of::<Self>();
        let mut through = start;
        start.checked_add(rows.len()).ok_or(Error::Invariant("history-gap"))?;
        for row in rows {
            b.work(1)?;
            bytes = bytes.checked_add(owned_value_bytes(row)).ok_or(Error::Limit("owned-bytes"))?;
            if is_partial(row) {
                let index = partial_index(row).filter(|i| *i >= floor && origin.is_some()).ok_or(Error::Invariant("history-gap"))?;
                through = through.max(index.checked_add(1).ok_or(Error::Invariant("history-gap"))?);
            }
        }
        let hold = b.reserve_owned(bytes)?;
        if let Some(origin) = &origin {
            match &mut *origin.storage() {
                Storage::Live { through: end, .. } => *end = (*end).max(through),
                Storage::Saved(frozen) if through > frozen.start + frozen.rows.as_slice().len() => return Err(Error::Invariant("history-gap")),
                _ => {}
            }
        }
        Ok(Arc::new(Self { origin, ids, floor, start, rows: rows.to_vec(), _hold: hold }))
    }

    fn resident(&self, index: usize, b: &Budget) -> Result<Option<&Value>, StageError> {
        b.work(1)?;
        if index < self.floor || index >= self.len() { return Err(gap()); }
        Ok(index.checked_sub(self.start).map(|i| &self.rows[i]))
    }

    fn stored(&self, index: usize, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Ir, StageError> {
        let origin = self.origin.as_ref().ok_or_else(gap)?;
        if projection == Projection::Field("chatId") {
            let id = origin.facts(false, |facts| facts.id(index).map(|id| Text::from_str(id, b)));
            if let Some(id) = id.flatten() { return Ok(Ir::Text(id?)); }
        }
        let mut store = origin.storage();
        match &mut *store {
            Storage::Live { lease, .. } => origin.row(lease, index, |text| project(text, projection, omit, b)),
            Storage::Saved(frozen) => frozen.read(index, projection, omit, b),
            Storage::Released => Err(gap()),
        }
    }
}

impl HistorySource for Original {
    fn len(&self) -> usize { self.start + self.rows.len() }

    fn floor(&self) -> usize { self.floor }

    fn is_record(&self, index: usize, b: &Budget) -> Result<bool, StageError> {
        if let Some(row) = self.resident(index, b)? { return Ok(row.is_object()); }
        let origin = self.origin.as_ref().ok_or_else(gap)?;
        let store = origin.storage();
        match &*store {
            Storage::Live { lease, .. } => origin.row(lease, index, |text| Ok(text.trim_start().starts_with('{'))),
            Storage::Saved(frozen) => Ok(frozen.row(index)?.fields.is_some()),
            Storage::Released => Err(gap()),
        }
    }

    fn read(&self, index: usize, projection: Projection, b: &Budget) -> Result<Ir, StageError> {
        self.read_masked(index, projection, HistoryMask::default(), b)
    }

    fn span(&self, range: std::ops::Range<usize>, b: &Budget) -> Result<HistorySpan, StageError> {
        if range.is_empty() || range.start < self.floor || range.end > self.len() { return Err(StageError::Invalid("history-range".into())); }
        let facts = if let Some(row) = self.resident(range.start, b)? { Some(row_span(row, range.start)) } else {
            let stored = range.start..range.end.min(self.start);
            self.origin.as_ref().and_then(|origin| origin.facts(true, |facts| facts.span(stored))).flatten()
        };
        let Some(facts) = facts else {
            return Ok(HistorySpan::single(range.start, &self.read(range.start, Projection::Field("disabled"), b)?));
        };
        Ok(HistorySpan { end: facts.end, enabled: facts.enabled, last_reset: facts.last_reset, parse_identity: facts.parse_identity,
            plain_body: facts.plain_body })
    }

    fn read_masked(&self, index: usize, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Ir, StageError> {
        let Some(row) = self.resident(index, b)? else {
            let Some(id) = self.ids.get(&index) else { return self.stored(index, projection, omit, b) };
            if let Projection::Field(field) = projection {
                if field == "chatId" { return Ok(Ir::Text(Text::from_str(id, b)?)); }
                return self.stored(index, projection, omit, b);
            }
            let mut row = self.stored(index, projection, omit, b)?;
            let value = if omit.chat_id { Ir::Null } else { Ir::Text(Text::from_str(id, b)?) };
            row.define(Text::from_str("chatId", b)?, value, b)?;
            return Ok(row);
        };
        if let Projection::Field(field) = projection {
            if field == PARTIAL { return Ok(Ir::Undefined); }
            if let Some(value) = row.get(field) { return Ok(history_value(value, b)?); }
            if !READ_FIELDS.contains(&field) {
                if let Some(position) = partial_index(row) { return self.stored(position, projection, omit, b); }
            }
            return Ok(Ir::Undefined);
        }
        let Some(fields) = row.as_object() else { return Ok(history_value(row, b)?) };
        let mut result = if projection == Projection::Full && is_partial(row) {
            // The resident copy owns these fields even when deleted. Keep the original key order.
            let stored = HistoryMask { role: true, data: true, chat_id: true };
            let mut result = self.stored(partial_index(row).ok_or_else(gap)?, projection, stored, b)?;
            if result.object().is_none() { return Err(gap()); }
            for key in READ_FIELDS {
                if !fields.contains_key(key) { result.take(key.as_bytes(), b)?; }
            }
            result
        } else if projection == Projection::Full && omit == HistoryMask::default() {
            return Ok(history_value(row, b)?);
        } else {
            Ir::Object(OwnedVec::new(b)?)
        };
        for (key, value) in fields {
            if key == PARTIAL || projection == Projection::Prompt && !READ_FIELDS.contains(&key.as_str()) { continue; }
            let field = if masked(key, omit) { Ir::Null } else { history_value(value, b)? };
            result.define(Text::from_str(key, b)?, field, b)?;
        }
        Ok(result)
    }
}

fn masked(key: &str, omit: HistoryMask) -> bool {
    match key {
        "role" => omit.role,
        "data" => omit.data,
        "chatId" => omit.chat_id,
        _ => false,
    }
}

fn field_offset(text: &str, raw: &str) -> Result<usize, StageError> {
    (raw.as_ptr() as usize).checked_sub(text.as_ptr() as usize).ok_or_else(gap)
}

// Skip overwritten values before allocating or decoding them. Null preserves key presence and order.
fn masked_object(length: usize, ranges: impl Iterator<Item = (usize, usize)>, b: &Budget,
    mut copy: impl FnMut(usize, usize, &mut OwnedVec<u8>) -> Result<(), StageError>) -> Result<Ir, StageError> {
    let mut bytes = OwnedVec::new(b)?;
    let mut position = 0usize;
    for (offset, size) in ranges {
        copy(position, offset.checked_sub(position).ok_or_else(gap)?, &mut bytes)?;
        bytes.extend(b"null")?;
        position = offset.checked_add(size).ok_or_else(gap)?;
    }
    copy(position, length.checked_sub(position).ok_or_else(gap)?, &mut bytes)?;
    decode(std::str::from_utf8(bytes.as_slice()).map_err(|_| gap())?, b)
}

fn projected_size<'a>(fields: impl Iterator<Item = (&'a str, usize)>, omit: HistoryMask) -> Result<(), StageError> {
    let mut bytes = 1usize;
    for (key, size) in fields {
        if !READ_FIELDS.contains(&key) || masked(key, omit) { continue; }
        bytes = bytes.saturating_add(key.len() + 4).saturating_add(size);
        if bytes > MAX_HISTORY_BYTES { return Err(StageError::Limit("history".into())); }
    }
    Ok(())
}

fn decode(text: &str, b: &Budget) -> Result<Ir, StageError> {
    if text.len() > MAX_HISTORY_BYTES { return Err(StageError::Limit("history".into())); }
    parse_json(text, b).map_err(|error| match StageError::from(error) {
        StageError::Invalid(_) => gap(),
        error => error,
    })
}

fn project(text: &str, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Ir, StageError> {
    let object = text.trim_start().starts_with('{');
    match projection {
        Projection::Full if object && omit != HistoryMask::default() => {
            let mut ranges = Vec::new();
            for (key, raw) in projected_fields(text, None).map_err(|_| gap())? {
                if masked(key, omit) { ranges.push((field_offset(text, raw.get())?, raw.get().len())); }
            }
            if ranges.is_empty() { return decode(text, b); }
            masked_object(text.len(), ranges.into_iter(), b, |offset, size, bytes| {
                bytes.extend(&text.as_bytes()[offset..offset + size])?;
                Ok(())
            })
        }
        Projection::Full => decode(text, b),
        Projection::Field(field) if !object || field == PARTIAL => Ok(Ir::Undefined),
        Projection::Field(field) => {
            let fields = projected_fields(text, Some(field)).map_err(|_| gap())?;
            fields.last().map_or(Ok(Ir::Undefined), |(_, value)| decode(value.get(), b))
        }
        Projection::Prompt if !object => decode(text, b),
        Projection::Prompt => {
            let fields = projected_fields(text, None).map_err(|_| gap())?;
            projected_size(fields.iter().map(|(key, raw)| (*key, raw.get().len())), omit)?;
            let mut value = Ir::Object(OwnedVec::new(b)?);
            for (key, raw) in fields {
                let field = if masked(key, omit) { Ir::Null } else { decode(raw.get(), b)? };
                value.define(Text::from_str(key, b)?, field, b)?;
            }
            Ok(value)
        }
    }
}

impl Origin {
    /// Without a proof the caller reads the rows themselves, also when the pages cannot be read.
    fn facts<T>(&self, load: bool, read: impl FnOnce(&history_facts::Snapshot) -> T) -> Option<T> {
        let cache = self.facts.as_ref()?;
        let mut storage = self.storage();
        let Storage::Live { lease, facts, .. } = &mut *storage else { return None };
        if facts.is_none() {
            if !load { return None; }
            let db = &lease.connection;
            let count = db.query_row("SELECT message_count FROM conversations WHERE generation=?1 AND character_id=?2 AND conversation_id=?3",
                rusqlite::params![self.generation, self.character_id, self.conversation_id], |row| row.get::<_, i64>(0)).ok()
                .and_then(|count| usize::try_from(count).ok());
            *facts = Some(count.and_then(|count| cache.load(db, &self.generation, &self.character_id, &self.conversation_id, count).ok()?));
        }
        facts.as_ref()?.as_ref().map(read)
    }

    fn storage(&self) -> MutexGuard<'_, Storage> { self.store.lock().unwrap_or_else(PoisonError::into_inner) }

    fn row<T>(&self, lease: &RevisionReadLease, index: usize, mut read: impl FnMut(&str) -> Result<T, StageError>) -> Result<T, StageError> {
        #[cfg(test)]
        if lease.connection.path().is_some_and(|path| ROW_READS.lock().unwrap_or_else(PoisonError::into_inner)
            .get_mut(std::path::Path::new(path)).is_some_and(|reads| {
                reads.read.insert(index);
                reads.refused == Some(index)
            })) { return Err(gap()); }
        let at = i64::try_from(index).map_err(|_| gap())?;
        let mut result = None;
        query::visit_messages::<super::StoreError>(&lease.connection, &self.generation, &self.character_id, &self.conversation_id,
            at..at.checked_add(1).ok_or_else(gap)?, false, |position, text| {
                if position == at { result = Some(read(text)); }
                Ok(false)
            }).map_err(|_| gap())?;
        result.ok_or_else(gap)?
    }

    fn detach(&self, start: usize, required: usize, b: &Budget) -> Result<(), StageError> {
        b.check()?;
        let mut storage = self.storage();
        let Storage::Live { lease, through, _release, .. } = &*storage else { return Ok(()) };
        let root = _release.database.as_deref().and_then(|path| path.parent()?.parent()).ok_or_else(gap)?;
        let mut frozen = Frozen { start, scratch: Scratch::new(root.to_path_buf()), rows: OwnedVec::new(b)?, fields: OwnedVec::new(b)? };
        let end = i64::try_from((*through).max(required)).map_err(|_| gap())?;
        let mut failure = None;
        query::visit_messages::<super::StoreError>(&lease.connection, &self.generation, &self.character_id, &self.conversation_id,
            start as i64..end, false, |position, text| {
                if position as usize != start + frozen.rows.as_slice().len() { return Err(invalid("history-gap")); }
                failure = frozen.push(text, b).err();
                Ok(failure.is_none())
            }).map_err(|_| gap())?;
        if let Some(error) = failure { return Err(error); }
        if frozen.rows.as_slice().len() != end as usize - start { return Err(gap()); }
        frozen.scratch.finish(b)?;
        let previous = std::mem::replace(&mut *storage, Storage::Saved(frozen));
        drop(storage);
        drop(previous);
        Ok(())
    }
}

struct FrozenField {
    key: String,
    offset: usize,
    size: usize,
    _hold: Charge,
}

impl Frozen {
    fn push(&mut self, text: &str, b: &Budget) -> Result<(), StageError> {
        let handle = self.scratch.append(text.as_bytes(), b)?;
        let fields = if text.trim_start().starts_with('{') {
            let start = self.fields.as_slice().len();
            super::partial_rows::visit_fields(text, |key, raw| {
                let hold = b.reserve_owned(key.capacity())?;
                self.fields.push(FrozenField { key, offset: field_offset(text, raw)?, size: raw.len(), _hold: hold })?;
                Ok(())
            })?;
            Some(start..self.fields.as_slice().len())
        } else { None };
        self.rows.push(FrozenRow { handle, length: text.len(), fields })?;
        Ok(())
    }

    fn row(&self, index: usize) -> Result<&FrozenRow, StageError> {
        self.rows.as_slice().get(index.checked_sub(self.start).ok_or_else(gap)?).ok_or_else(gap)
    }

    fn read(&mut self, index: usize, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Ir, StageError> {
        let row = self.row(index)?;
        let (handle, length, fields) = (row.handle, row.length, row.fields.clone());
        if let Projection::Field(field) = projection {
            if field == PARTIAL || fields.is_none() { return Ok(Ir::Undefined); }
        }
        if let Some(range) = fields {
            let fields = &self.fields.as_slice()[range];
            let field_handle = |field: &FrozenField| handle.slice(field.offset, field.size).ok_or_else(gap);
            match projection {
                Projection::Field(key) => {
                    let Some(field) = fields.iter().rev().find(|field| field.key == key) else { return Ok(Ir::Undefined) };
                    return Self::decode(&mut self.scratch, field_handle(field)?, b);
                }
                Projection::Prompt => {
                    projected_size(fields.iter().map(|field| (field.key.as_str(), field.size)), omit)?;
                    let mut row = Ir::Object(OwnedVec::new(b)?);
                    for field in fields {
                        let key = field.key.as_str();
                        if !READ_FIELDS.contains(&key) { continue; }
                        let value = if masked(key, omit) { Ir::Null } else { Self::decode(&mut self.scratch, field_handle(field)?, b)? };
                        row.define(Text::from_str(key, b)?, value, b)?;
                    }
                    return Ok(row);
                }
                Projection::Full if fields.iter().any(|field| masked(&field.key, omit)) => {
                    let skips = fields.iter().filter(|field| masked(&field.key, omit)).map(|field| (field.offset, field.size));
                    return masked_object(length, skips, b, |offset, size, bytes| {
                        let (part, _hold) = self.scratch.read(handle.slice(offset, size).ok_or_else(gap)?, b)?;
                        bytes.extend(&part)?;
                        Ok(())
                    });
                }
                Projection::Full => {}
            }
        }
        Self::decode(&mut self.scratch, handle, b)
    }

    fn decode(scratch: &mut Scratch, handle: Handle, b: &Budget) -> Result<Ir, StageError> {
        let (bytes, _hold) = scratch.read(handle, b)?;
        decode(std::str::from_utf8(&bytes).map_err(|_| gap())?, b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{preparation_tests::{database, stored}, ConversationMutation, WorkingSetCommit};
    use crate::persistent_store::script_access::Target;
    use serde_json::json;

    impl LuaHistorySource {
        pub(crate) fn fixture(rows: &[Value]) -> (tempfile::TempDir, Self) {
            let (dir, mut store, intent) = stored(&database(&json!({ "messages": rows })));
            let target = intent.target;
            let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
            let source = store.take_lua_history_source(&target.character_id, &target.conversation_id, &lease, rows.len()).unwrap();
            store.release_revision(&lease).unwrap();
            (dir, source)
        }
    }

    fn budget() -> Budget {
        Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, Arc::default()).unwrap()
    }

    fn json(row: &Ir, b: &Budget) -> Value {
        serde_json::from_slice(&risunest_ir::json::stringify_bytes(row, b).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn a_field_read_does_not_materialize_the_body_before_or_after_detaching() {
        let rows = json!([{"role":"user","chatId":"first","data":"x".repeat(8192),"saying":null,"custom":true}]);
        let (_dir, mut store, intent) = stored(&database(&json!({ "messages": rows })));
        let target = intent.target;
        let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
        let (start, tail) = store.generation_bounded_tail(&target.character_id, &target.conversation_id, &lease, 1, 512).unwrap();
        assert_eq!(start, 1);
        assert!(tail.is_empty());
        let source = store.take_lua_history_source(&target.character_id, &target.conversation_id, &lease, start).unwrap();
        let b = budget();
        let original = source.source(&tail, &b).unwrap();
        let small = Budget::new(risunest_ir::Limits { max_owned_bytes: 2048, max_json_bytes: 512,
            ..crate::native_generation::prepare::PREPARATION_LIMITS }, Arc::default()).unwrap();
        let omit = HistoryMask { data: true, ..HistoryMask::default() };
        let patched = source.row_masked(0, omit).unwrap();
        assert!(is_partial(&patched));
        assert_eq!(patched.get("data"), Some(&Value::Null));
        let edited = Budget::new(risunest_ir::Limits { max_owned_bytes: 8192, max_json_bytes: 512,
            ..crate::native_generation::prepare::PREPARATION_LIMITS }, Arc::default()).unwrap();
        let check = || {
            assert!(original.is_record(0, &small).unwrap());
            assert!(matches!(original.read(0, Projection::Field("role"), &small).unwrap(), Ir::Text(value) if value.equals_ascii(b"user")));
            assert!(matches!(original.read(0, Projection::Field("saying"), &small).unwrap(), Ir::Null));
            assert!(matches!(original.read(0, Projection::Field("name"), &small).unwrap(), Ir::Undefined));
            assert!(matches!(original.read(0, Projection::Field("custom"), &small).unwrap(), Ir::Bool(true)));
            assert!(matches!(original.read(0, Projection::Full, &small), Err(StageError::Limit(_))));
            assert_eq!(json(&original.read_masked(0, Projection::Full, omit, &edited).unwrap(), &b),
                json!({"role":"user","chatId":"first","data":null,"saying":null,"custom":true}));
            assert_eq!(json(&original.read_masked(0, Projection::Prompt, omit, &edited).unwrap(), &b),
                json!({"role":"user","chatId":"first","data":null,"saying":null}));
            assert_eq!(json(&original.read(0, Projection::Full, &b).unwrap(), &b), rows[0]);
            assert_eq!(original.span(0..1, &b).unwrap().enabled, 1);
        };
        check();
        assert_eq!(source.row(0).unwrap()["chatId"], "first");
        assert_eq!(store.active_revision_readers(), 1);
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancelled = Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, cancel).unwrap();
        assert!(matches!(source.detach(&tail, &cancelled), Err(StageError::Cancelled)));
        source.detach(&tail, &b).unwrap();
        assert_eq!(store.active_revision_readers(), 0);
        assert_eq!(source.row(0).unwrap_err(), super::super::StoreError::SnapshotReleased);
        check();
    }

    #[test]
    fn a_visible_projected_message_keeps_its_other_fields_and_the_overridden_values() {
        let rows = json!([{"role":"char","data":"hidden","chatId":"a"},
            {"role":"user","data":"previous".repeat(1024),"chatId":"b","meta":{"keep":true},"name":"removed"},
            {"role":"char","data":"last","chatId":"c"}]);
        let (_dir, mut store, intent) = stored(&database(&json!({ "messages": rows })));
        let target = intent.target;
        let b = budget();
        for (start, explicit) in [(0, false), (1, false), (1, true)] {
            let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
            let (mut history, _) = store.generation_fields_at_lease(&target, &[], &[], &lease).unwrap();
            if start > 0 { history.window = Some(super::super::StoredWindow { start, ended_at_all_before: false }); }
            history.messages = store.generation_read_rows(&target.character_id, &target.conversation_id,
                &lease, start..3, false, MAX_HISTORY_BYTES).unwrap();
            store.generation_attach_history(&mut history, &target.character_id, &target.conversation_id, &lease, explicit).unwrap();
            assert_eq!(history.paged_default(), !explicit);
            if !explicit { assert_eq!(history.id_at(0).unwrap().as_deref(), Some("a")); }
            let row = &mut history.messages[1 - start];
            assert!(is_partial(row));
            row["data"] = "edited".into();
            row.as_object_mut().unwrap().shift_remove("name");
            if explicit { history.detach(&b).unwrap(); }
            let source = history.required_source(&b).unwrap();
            history.messages[1 - start]["data"] = "later".into();
            assert_eq!(source.floor(), if explicit { start } else { 0 });
            assert_eq!(source.len(), 3);
            assert_eq!(source.read(0, Projection::Full, &b).is_err(), explicit);
            assert_eq!(json(&source.read(1, Projection::Prompt, &b).unwrap(), &b),
                json!({"role":"user","data":"edited","chatId":"b"}));
            assert_eq!(json(&source.read(1, Projection::Field("meta"), &b).unwrap(), &b), json!({"keep":true}));
            history.detach(&b).unwrap();
            assert_eq!(store.active_revision_readers(), 0);
            let small = Budget::new(risunest_ir::Limits { max_json_bytes: 512,
                ..crate::native_generation::prepare::PREPARATION_LIMITS }, Arc::default()).unwrap();
            let full = source.read(1, Projection::Full, &small).unwrap();
            assert_eq!(risunest_ir::json::stringify_bytes(&full, &b).unwrap().unwrap(),
                br#"{"role":"user","data":"edited","chatId":"b","meta":{"keep":true}}"#);
            assert_eq!(source.read(0, Projection::Full, &b).is_err(), explicit);
        }
    }

    #[test]
    fn preview_assignments_follow_the_chosen_view_only() {
        let (_dir, mut source) = LuaHistorySource::fixture(&[json!({"role":"user","data":"one","chatId":null})]);
        let b = budget();
        let original = source.source(&[], &b).unwrap();
        let ordinary = source.clone();
        source.set_preview_ids(BTreeMap::from([(0, "preview".into())]));
        let preview = source.source(&[], &b).unwrap();
        assert_eq!(source.row(0).unwrap()["chatId"], "preview");
        assert_eq!(source.id_at(0).unwrap().as_deref(), Some("preview"));
        assert_eq!(ordinary.id_at(0).unwrap(), None);
        source.detach(&[], &b).unwrap();
        assert!(matches!(original.read(0, Projection::Field("chatId"), &b).unwrap(), Ir::Null));
        assert_eq!(json(&preview.read(0, Projection::Field("chatId"), &b).unwrap(), &b), "preview");
        for projection in [Projection::Prompt, Projection::Full] {
            assert_eq!(json(&preview.read(0, projection, &b).unwrap(), &b)["chatId"], "preview");
        }
    }

    #[test]
    fn a_captured_source_keeps_its_revision_beside_a_newer_one() {
        let messages = json!([{"role":"user","data":"before","chatId":"a"}, {"role":"char","data":"tail","chatId":"b"}]);
        let (_dir, mut store, intent) = stored(&database(&json!({ "messages": messages })));
        let target = intent.target;
        let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
        let source = store.take_lua_history_source(&target.character_id, &target.conversation_id, &lease, 2).unwrap();
        let listener = source.clone();
        let b = budget();
        let frozen = source.source(&[], &b).unwrap();
        let changed = json!({"role":"user","data":"after","chatId":"a"});
        store.commit(&WorkingSetCommit {
            expected_revision: target.expected_revision,
            conversations: Some(vec![ConversationMutation::ReplaceRange {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(), start: 0,
                delete_count: 1, messages: vec![changed.clone()], conversation: None, configured_index: None, patch: None,
            }]), ..Default::default()
        }).unwrap();
        store.release_revision(&lease).unwrap();
        assert_eq!(listener.row(0).unwrap()["data"], "before");
        let target = Target {
            character_id: target.character_id, conversation_id: target.conversation_id, library_identity: target.library_identity,
            binding_authority: target.binding_authority,
        };
        let view = store.script_read_view(&target).unwrap();
        let newer = view.into_lua_history_source(&target, 1).unwrap();
        assert_eq!(newer.len(), 1);
        assert_eq!(newer.row(0).unwrap()["data"], changed["data"]);
        assert_eq!(newer.row(1).unwrap_err(), invalid("history-gap"));
        assert_eq!(listener.row(0).unwrap()["data"], "before");
        assert_eq!(json(&frozen.read(0, Projection::Full, &b).unwrap(), &b), messages[0]);
        drop(frozen);
        drop((source, listener, newer));
        assert_eq!(store.active_readers.active_count(), 0);
    }

    #[test]
    fn a_page_near_the_decoded_limit_reuses_adjacent_messages_in_both_directions() {
        let rows: Vec<_> = (0..PAGE_ROWS).map(|index| json!({
            "role":"user", "data":"x".repeat(PAGE_BYTES / PAGE_ROWS - 300), "chatId":index.to_string()
        })).collect();
        let (_dir, source) = LuaHistorySource::fixture(&rows);
        for (start, adjacent) in [(0, 1), (PAGE_ROWS - 1, PAGE_ROWS - 2)] {
            let first = source.row(start).unwrap();
            assert_eq!(source.row(adjacent).unwrap()["chatId"], adjacent.to_string());
            assert!(Arc::ptr_eq(&first, &source.row(start).unwrap()));
        }
    }

    #[test]
    fn the_read_limit_counts_only_the_requested_message_and_its_exposed_fields() {
        let (_dir, source) = LuaHistorySource::fixture(&[
            json!({"role":"user","data":"one","chatId":"a"}),
            json!({"role":"user","data":"x".repeat(300),"chatId":"b"}),
            json!({"role":"char","data":"three","time":123,"chatId":"c","saying":"speaker","name":"alias","extra":"x".repeat(300)}),
        ]);
        let mut reader = source.reader();
        assert_eq!(reader.row(0, 160).unwrap()["data"], "one");
        assert_eq!(reader.row(1, 160).unwrap_err(), invalid("history-limit"));
        let row = reader.row(2, 160).unwrap();
        assert_eq!(row["data"], "three");
        assert_eq!(row["role"], "char");
        assert_eq!(row["chatId"], "c");
        assert_eq!(row["time"], 123);
        assert_eq!(row["saying"], "speaker");
        assert_eq!(row["name"], "alias");
    }
}
