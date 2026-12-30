//! Immutable message views backed by a captured revision and bounded resident overrides.

use super::{invalid, partial_rows::{read_row, read_size}, query, PersistentStore, StoreResult, MAX_HISTORY_BYTES};
use super::super::{checkpoint_after_detached_release, script_access::owned_value_bytes, snapshot::{ActiveReaderRegistry, RevisionReadLease}};
use super::partial_rows::{is_partial, projected_fields, PARTIAL, READ_FIELDS};
use crate::native_generation::{operation::history_value, prepared_history::{Handle, Scratch}};
use risunest_ir::{Budget, Text, Value as Ir, budget::{Charge, OwnedVec}, history::{HistoryRef, HistorySource, Projection},
    json::parse_json, stage::StageError};
use serde_json::Value;
use std::{fmt, path::PathBuf, sync::{Arc, Mutex, MutexGuard, PoisonError}};

const PAGE_ROWS: usize = 32;
const PAGE_BYTES: usize = 256 * 1024;

/// All listeners see the same revision, including a script suspended while its owner refreshes the view.
#[derive(Clone)]
pub(crate) struct LuaHistorySource(Arc<Mutex<Reader>>);

impl fmt::Debug for LuaHistorySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.debug_struct("LuaHistorySource").finish_non_exhaustive() }
}

struct Reader {
    origin: Arc<Origin>,
    end: usize,
    page_start: usize,
    page: Vec<Arc<Value>>,
}

struct Origin {
    character_id: String,
    conversation_id: String,
    generation: String,
    revision: i64,
    explicit: bool,
    store: Mutex<Storage>,
}

enum Storage {
    Live {
        lease: RevisionReadLease,
        // Drop after the lease so this transaction no longer keeps the WAL pinned.
        _release: AfterLease,
        through: usize,
    },
    Saved(Frozen),
}

struct Frozen {
    start: usize,
    scratch: Scratch,
    rows: OwnedVec<FrozenRow>,
    fields: OwnedVec<(&'static str, Handle)>,
}

struct FrozenRow {
    handle: Handle,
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
        Ok(LuaHistorySource::new(reader, character_id, conversation_id, end))
    }

    /// A recent resident tail is optional. An oversized last body must not prevent a small indexed read.
    pub(crate) fn generation_bounded_tail(&self, character_id: &str, conversation_id: &str, lease: &str, total: usize,
        max_bytes: usize) -> StoreResult<(usize, Vec<Value>)> {
        let (db, target) = self.read_view(lease)?;
        let mut rows = Vec::new();
        let mut remaining = PAGE_BYTES.min(max_bytes);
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
    pub(in crate::persistent_store) fn new(lease: RevisionReadLease, character_id: &str, conversation_id: &str, end: usize) -> Self {
        Self::capture(lease, character_id, conversation_id, end, false)
    }

    pub(super) fn capture(lease: RevisionReadLease, character_id: &str, conversation_id: &str, end: usize, explicit: bool) -> Self {
        let release = AfterLease { database: lease.connection.path().map(PathBuf::from), readers: lease.active_readers() };
        let origin = Arc::new(Origin {
            character_id: character_id.to_owned(), conversation_id: conversation_id.to_owned(), explicit,
            generation: lease.target.generation.clone(), revision: lease.target.revision,
            store: Mutex::new(Storage::Live { lease, _release: release, through: end }),
        });
        Self(Arc::new(Mutex::new(Reader {
            origin, end, page_start: 0, page: Vec::new(),
        })))
    }

    fn reader(&self) -> MutexGuard<'_, Reader> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }

    pub(crate) fn len(&self) -> usize { self.reader().end }

    pub(crate) fn explicit(&self) -> bool { self.reader().origin.explicit }

    pub(crate) fn source(&self, rows: &[Value], b: &Budget) -> Result<HistoryRef, risunest_ir::Error> {
        let reader = self.reader();
        let (origin, end) = (reader.origin.clone(), reader.end);
        drop(reader);
        let floor = if origin.explicit { end } else { 0 };
        Original::capture(Some(origin), floor, end, rows, b)
    }

    pub(crate) fn resident(start: usize, rows: &[Value], b: &Budget) -> Result<HistoryRef, risunest_ir::Error> {
        Original::capture(None, start, start, rows, b)
    }

    pub(crate) fn detach(&self, b: &Budget) -> Result<(), StageError> {
        let reader = self.reader();
        let (origin, end) = (reader.origin.clone(), reader.end);
        drop(reader);
        origin.detach(if origin.explicit { end } else { 0 }, b)
    }

    pub(crate) fn stored_row(source: Option<&Self>, absolute: usize) -> StoreResult<Value> {
        source.ok_or_else(|| invalid("history-gap"))?.row(absolute).map(|row| (*row).clone())
    }

    /// Publish a fresh prefix and invalidate its old page together, before resuming any waiting Lua script.
    pub(crate) fn replace_with(&self, new: Self) -> StoreResult<()> {
        let next = Arc::try_unwrap(new.0).map_err(|_| invalid("shared-history"))?.into_inner().unwrap_or_else(PoisonError::into_inner);
        let mut current = self.reader();
        if next.origin.character_id != current.origin.character_id || next.origin.conversation_id != current.origin.conversation_id
            || next.origin.generation != current.origin.generation || next.origin.revision < current.origin.revision
            || next.origin.explicit != current.origin.explicit {
            return Err(invalid("stale-target"));
        }
        let previous = std::mem::replace(&mut *current, next);
        drop(current);
        drop(previous);
        Ok(())
    }

    pub(crate) fn row(&self, index: usize) -> StoreResult<Arc<Value>> { self.reader().row(index, MAX_HISTORY_BYTES) }
}

impl Reader {
    fn row(&mut self, index: usize, max_bytes: usize) -> StoreResult<Arc<Value>> {
        if index >= self.end || self.origin.explicit { return Err(invalid("history-gap")); }
        if let Some(row) = index.checked_sub(self.page_start).and_then(|at| self.page.get(at)) { return Ok(row.clone()); }
        let store = self.origin.storage();
        let Storage::Live { lease, .. } = &*store else { return Err(invalid("history-gap")); };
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
    fn capture(origin: Option<Arc<Origin>>, floor: usize, start: usize, rows: &[Value], b: &Budget)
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
        Ok(Arc::new(Self { origin, floor, start, rows: rows.to_vec(), _hold: hold }))
    }

    fn resident(&self, index: usize, b: &Budget) -> Result<Option<&Value>, StageError> {
        b.work(1)?;
        if index < self.floor || index >= self.len() { return Err(gap()); }
        Ok(index.checked_sub(self.start).map(|i| &self.rows[i]))
    }

    fn stored(&self, index: usize, projection: Projection, b: &Budget) -> Result<Ir, StageError> {
        let origin = self.origin.as_ref().ok_or_else(gap)?;
        let mut store = origin.storage();
        match &mut *store {
            Storage::Live { lease, .. } => origin.row(lease, index, |text| project(text, projection, b)),
            Storage::Saved(frozen) => frozen.read(index, projection, b),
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
        }
    }

    fn read(&self, index: usize, projection: Projection, b: &Budget) -> Result<Ir, StageError> {
        let Some(row) = self.resident(index, b)? else { return self.stored(index, projection, b) };
        if let Projection::Field(field) = projection {
            if field == PARTIAL { return Ok(Ir::Undefined); }
            if let Some(value) = row.get(field) { return Ok(history_value(value, b)?); }
            if !READ_FIELDS.contains(&field) {
                if let Some(position) = partial_index(row) { return self.stored(position, projection, b); }
            }
            return Ok(Ir::Undefined);
        }
        let Some(fields) = row.as_object() else { return Ok(history_value(row, b)?) };
        if projection == Projection::Prompt {
            let mut result = Ir::Object(OwnedVec::new(b)?);
            for (key, value) in fields {
                if READ_FIELDS.contains(&key.as_str()) { result.define(Text::from_str(key, b)?, history_value(value, b)?, b)?; }
            }
            return Ok(result);
        }
        let Some(position) = partial_index(row) else { return Ok(history_value(row, b)?) };
        let mut result = self.stored(position, Projection::Full, b)?;
        if result.object().is_none() { return Err(gap()); }
        for key in READ_FIELDS {
            if !fields.contains_key(key) { result.take(key.as_bytes(), b)?; }
        }
        for (key, value) in fields {
            if key != PARTIAL { result.define(Text::from_str(key, b)?, history_value(value, b)?, b)?; }
        }
        Ok(result)
    }
}

fn decode(text: &str, b: &Budget) -> Result<Ir, StageError> {
    if text.len() > MAX_HISTORY_BYTES { return Err(StageError::Limit("history".into())); }
    Ok(parse_json(text, b)?)
}

fn project(text: &str, projection: Projection, b: &Budget) -> Result<Ir, StageError> {
    let object = text.trim_start().starts_with('{');
    match projection {
        Projection::Full => decode(text, b),
        Projection::Field(field) if !object || field == PARTIAL => Ok(Ir::Undefined),
        Projection::Field(field) => {
            let fields = projected_fields(text, Some(field)).map_err(|_| gap())?;
            fields.last().map_or(Ok(Ir::Undefined), |(_, value)| decode(value.get(), b))
        }
        Projection::Prompt if !object => decode(text, b),
        Projection::Prompt => {
            let mut value = Ir::Object(OwnedVec::new(b)?);
            for (key, raw) in projected_fields(text, None).map_err(|_| gap())? {
                value.define(Text::from_str(key, b)?, decode(raw.get(), b)?, b)?;
            }
            Ok(value)
        }
    }
}

impl Origin {
    fn storage(&self) -> MutexGuard<'_, Storage> { self.store.lock().unwrap_or_else(PoisonError::into_inner) }

    fn row<T>(&self, lease: &RevisionReadLease, index: usize, mut read: impl FnMut(&str) -> Result<T, StageError>) -> Result<T, StageError> {
        let at = i64::try_from(index).map_err(|_| gap())?;
        let mut result = None;
        query::visit_messages::<super::StoreError>(&lease.connection, &self.generation, &self.character_id, &self.conversation_id,
            at..at.checked_add(1).ok_or_else(gap)?, false, |position, text| {
                if position == at { result = Some(read(text)); }
                Ok(false)
            }).map_err(|_| gap())?;
        result.ok_or_else(gap)?
    }

    fn detach(&self, start: usize, b: &Budget) -> Result<(), StageError> {
        b.check()?;
        let mut storage = self.storage();
        let Storage::Live { lease, through, _release } = &*storage else { return Ok(()) };
        let root = _release.database.as_deref().and_then(|path| path.parent()?.parent()).ok_or_else(gap)?;
        let mut frozen = Frozen { start, scratch: Scratch::new(root.to_path_buf()), rows: OwnedVec::new(b)?, fields: OwnedVec::new(b)? };
        let end = i64::try_from(*through).map_err(|_| gap())?;
        let mut failure = None;
        query::visit_messages::<super::StoreError>(&lease.connection, &self.generation, &self.character_id, &self.conversation_id,
            start as i64..end, false, |position, text| {
                if position as usize != start + frozen.rows.as_slice().len() { return Err(invalid("history-gap")); }
                failure = frozen.push(text, b).err();
                Ok(failure.is_none())
            }).map_err(|_| gap())?;
        if let Some(error) = failure { return Err(error); }
        if frozen.rows.as_slice().len() != *through - start { return Err(gap()); }
        frozen.scratch.finish(b)?;
        let previous = std::mem::replace(&mut *storage, Storage::Saved(frozen));
        drop(storage);
        drop(previous);
        Ok(())
    }
}

impl Frozen {
    fn push(&mut self, text: &str, b: &Budget) -> Result<(), StageError> {
        let handle = self.scratch.append(text.as_bytes(), b)?;
        let fields = if text.trim_start().starts_with('{') {
            let start = self.fields.as_slice().len();
            for (key, raw) in projected_fields(text, None).map_err(|_| gap())? {
                let raw = raw.get();
                let offset = (raw.as_ptr() as usize).checked_sub(text.as_ptr() as usize).ok_or_else(gap)?;
                self.fields.push((key, handle.slice(offset, raw.len()).ok_or_else(gap)?))?;
            }
            Some(start..self.fields.as_slice().len())
        } else { None };
        self.rows.push(FrozenRow { handle, fields })?;
        Ok(())
    }

    fn row(&self, index: usize) -> Result<&FrozenRow, StageError> {
        self.rows.as_slice().get(index.checked_sub(self.start).ok_or_else(gap)?).ok_or_else(gap)
    }

    fn read(&mut self, index: usize, projection: Projection, b: &Budget) -> Result<Ir, StageError> {
        let row = self.row(index)?;
        let handle = row.handle;
        let fields = row.fields.clone();
        if let Projection::Field(field) = projection {
            if field == PARTIAL || fields.is_none() { return Ok(Ir::Undefined); }
        }
        if let Some(range) = fields {
            let fields = &self.fields.as_slice()[range];
            match projection {
                Projection::Field(field) if READ_FIELDS.contains(&field) => {
                    let Some((_, handle)) = fields.iter().rev().find(|(key, _)| *key == field) else { return Ok(Ir::Undefined) };
                    return Self::decode(&mut self.scratch, *handle, Projection::Full, b);
                }
                Projection::Prompt => {
                    let mut row = Ir::Object(OwnedVec::new(b)?);
                    for (key, handle) in fields {
                        row.define(Text::from_str(key, b)?, Self::decode(&mut self.scratch, *handle, Projection::Full, b)?, b)?;
                    }
                    return Ok(row);
                }
                _ => {}
            }
        }
        Self::decode(&mut self.scratch, handle, projection, b)
    }

    fn decode(scratch: &mut Scratch, handle: Handle, projection: Projection, b: &Budget) -> Result<Ir, StageError> {
        let (bytes, _hold) = scratch.read(handle, b)?;
        project(std::str::from_utf8(&bytes).map_err(|_| gap())?, projection, b)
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
        let rows = json!([{"role":"user","chatId":"first","data":"x".repeat(8192),"saying":null}]);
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
        let check = || {
            assert!(original.is_record(0, &small).unwrap());
            assert!(matches!(original.read(0, Projection::Field("role"), &small).unwrap(), Ir::Text(value) if value.equals_ascii(b"user")));
            assert!(matches!(original.read(0, Projection::Field("saying"), &small).unwrap(), Ir::Null));
            assert!(matches!(original.read(0, Projection::Field("name"), &small).unwrap(), Ir::Undefined));
            assert!(matches!(original.read(0, Projection::Full, &small), Err(StageError::Limit(_))));
            assert_eq!(json(&original.read(0, Projection::Full, &b).unwrap(), &b), rows[0]);
            assert_eq!(original.span(0..1, &b).unwrap().enabled, 1);
        };
        check();
        assert_eq!(store.active_revision_readers(), 1);
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancelled = Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, cancel).unwrap();
        assert!(matches!(source.detach(&cancelled), Err(StageError::Cancelled)));
        source.detach(&b).unwrap();
        assert_eq!(store.active_revision_readers(), 0);
        check();
    }

    #[test]
    fn a_visible_projected_message_keeps_its_other_fields_and_the_overridden_values() {
        let rows = json!([{"role":"char","data":"hidden","chatId":"a"},
            {"role":"user","data":"previous","chatId":"b","meta":{"keep":true},"name":"removed"},
            {"role":"char","data":"last","chatId":"c"}]);
        let (_dir, mut store, intent) = stored(&database(&json!({ "messages": rows })));
        let target = intent.target;
        let b = budget();
        for explicit in [false, true] {
            let start = usize::from(explicit);
            let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
            let (mut history, _) = store.generation_fields_at_lease(&target, &[], &[], &lease).unwrap();
            if explicit { history.window = Some(super::super::StoredWindow { start, ended_at_all_before: false }); }
            history.messages = store.generation_read_rows(&target.character_id, &target.conversation_id,
                &lease, start..3, false, MAX_HISTORY_BYTES).unwrap();
            store.generation_attach_history(&mut history, &target.character_id, &target.conversation_id, &lease, explicit).unwrap();
            let row = &mut history.messages[1 - start];
            assert!(is_partial(row));
            row["data"] = "edited".into();
            row.as_object_mut().unwrap().shift_remove("name");
            let source = history.required_source(&b).unwrap();
            history.messages[1 - start]["data"] = "later".into();
            assert_eq!(source.floor(), start);
            assert_eq!(source.len(), 3);
            assert_eq!(source.read(0, Projection::Full, &b).is_err(), explicit);
            assert_eq!(json(&source.read(1, Projection::Prompt, &b).unwrap(), &b),
                json!({"role":"user","data":"edited","chatId":"b"}));
            assert_eq!(json(&source.read(1, Projection::Field("meta"), &b).unwrap(), &b), json!({"keep":true}));
            history.detach(&b).unwrap();
            assert_eq!(store.active_revision_readers(), 0);
            assert_eq!(json(&source.read(1, Projection::Full, &b).unwrap(), &b),
                json!({"role":"user","data":"edited","chatId":"b","meta":{"keep":true}}));
            assert_eq!(source.read(0, Projection::Full, &b).is_err(), explicit);
        }
    }

    #[test]
    fn a_wait_switches_every_reader_to_the_new_revision_and_prefix_length() {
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
        let suffix = view.read_range(&target, 1, false, 256).unwrap().unwrap();
        assert_eq!(suffix[0]["data"], "tail");
        source.replace_with(view.into_lua_history_source(&target, 1).unwrap()).unwrap();
        assert_eq!(listener.len(), 1);
        assert_eq!(listener.row(0).unwrap()["data"], changed["data"]);
        assert_eq!(listener.row(1).unwrap_err(), invalid("history-gap"));
        assert_eq!(json(&frozen.read(0, Projection::Full, &b).unwrap(), &b), messages[0]);
        drop(frozen);
        drop(source);
        drop(listener);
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
