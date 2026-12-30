//! Older messages exposed to Lua, outside the suffix prepared for a prompt.

use super::{invalid, partial_rows::{read_row, read_size}, query, PersistentStore, StoreResult, MAX_HISTORY_BYTES};
use super::super::{checkpoint_after_detached_release, script_access::owned_value_bytes, snapshot::{self, ActiveReaderRegistry, RevisionReadLease}};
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
    lease: RevisionReadLease,
    // Drop after the lease so this transaction no longer keeps the WAL pinned.
    _release: AfterLease,
    character_id: String,
    conversation_id: String,
    end: usize,
    page_start: usize,
    page: Vec<Arc<Value>>,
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

#[cfg(test)]
type ReviewHook = (PathBuf, usize, Option<Box<dyn FnOnce() + Send>>);
#[cfg(test)]
static REVIEW_BEFORE_SOURCE: Mutex<Vec<ReviewHook>> = Mutex::new(Vec::new());

#[cfg(test)]
impl PersistentStore {
    /// Another writer commits right before the (`skip` + 1)th source of this library opens.
    pub(crate) fn review_write_before_source(&self, skip: usize) {
        let mut other = self.open_native_job_store().unwrap();
        REVIEW_BEFORE_SOURCE.lock().unwrap().push((self.database_path.clone(), skip, Some(Box::new(move || {
            let expected_revision = other.revision().unwrap();
            other.commit(&super::WorkingSetCommit { expected_revision, root_mutations: Some(vec![super::super::RootMutation::Set {
                key: "globalChatVariables".into(), value: serde_json::json!({ "toggle_other": "1" }) }]), ..Default::default() }).unwrap();
        }))));
    }
}

impl PersistentStore {
    /// A worker can outlive the caller's lease. Pin the same revision independently, refusing a concurrent change.
    pub(crate) fn lua_history_source(&self, character_id: &str, conversation_id: &str, lease: &str, end: usize)
        -> StoreResult<LuaHistorySource> {
        let (_, target) = self.read_view(lease)?;
        #[cfg(test)]
        {
            let due = REVIEW_BEFORE_SOURCE.lock().unwrap().iter_mut().find(|(path, _, _)| *path == self.database_path).and_then(|(_, skip, run)| {
                if *skip == 0 { run.take() } else { *skip -= 1; None }
            });
            if let Some(run) = due { run(); }
        }
        let (_, reader) = snapshot::acquire_revision(&self.database_path, Some(target.revision), self.active_readers.clone())?;
        if reader.target.generation != target.generation { return Err(invalid("stale-target")); }
        Ok(LuaHistorySource::new(reader, character_id, conversation_id, end))
    }
}

impl LuaHistorySource {
    pub(in crate::persistent_store) fn new(lease: RevisionReadLease, character_id: &str, conversation_id: &str, end: usize) -> Self {
        let release = AfterLease { database: lease.connection.path().map(PathBuf::from), readers: lease.active_readers() };
        Self(Arc::new(Mutex::new(Reader {
            lease, _release: release, character_id: character_id.to_owned(), conversation_id: conversation_id.to_owned(),
            end, page_start: 0, page: Vec::new(),
        })))
    }

    fn reader(&self) -> MutexGuard<'_, Reader> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }

    pub(crate) fn len(&self) -> usize { self.reader().end }

    /// Publish a fresh prefix and invalidate its old page together, before resuming any waiting Lua script.
    pub(crate) fn replace_with(&self, new: Self) -> StoreResult<()> {
        let next = Arc::try_unwrap(new.0).map_err(|_| invalid("shared-history"))?.into_inner().unwrap_or_else(PoisonError::into_inner);
        let mut current = self.reader();
        if next.character_id != current.character_id || next.conversation_id != current.conversation_id
            || next.lease.target.generation != current.lease.target.generation || next.lease.target.revision < current.lease.target.revision {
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
        if index >= self.end { return Err(invalid("history-gap")); }
        if let Some(row) = index.checked_sub(self.page_start).and_then(|at| self.page.get(at)) { return Ok(row.clone()); }
        let db = &self.lease.connection;
        let generation = &self.lease.target.generation;
        let start = index - index % PAGE_ROWS;
        let end = self.end.min(start.saturating_add(PAGE_ROWS));
        // The size query reads no message bodies. A large neighbour must not make a small read expensive or fail.
        let bytes = query::message_bytes(db, generation, &self.character_id, &self.conversation_id, start as i64..end as i64)?;
        let range = if bytes <= PAGE_BYTES.min(max_bytes) { start..end } else { index..index + 1 };
        let mut page = Vec::with_capacity(range.len());
        query::visit_messages(db, generation, &self.character_id, &self.conversation_id, range.start as i64..range.end as i64, false,
            |position, text| {
                if position as usize != range.start + page.len() { return Err(invalid("history-gap")); }
                if text.len() > max_bytes && read_size(text) > max_bytes { return Err(invalid("history-limit")); }
                page.push(Arc::new(read_row(text, position)?));
                Ok(true)
            })?;
        if page.len() != range.len() { return Err(invalid("history-gap")); }
        let row = page[index - range.start].clone();
        if page.iter().map(|row| owned_value_bytes(row)).sum::<usize>() <= PAGE_BYTES {
            self.page_start = range.start;
            self.page = page;
        }
        Ok(row)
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
            let source = store.lua_history_source(&target.character_id, &target.conversation_id, &lease, rows.len()).unwrap();
            store.release_revision(&lease).unwrap();
            (dir, source)
        }
    }

    #[test]
    fn a_wait_switches_every_reader_to_the_new_revision_and_prefix_length() {
        let messages = json!([{"role":"user","data":"before","chatId":"a"}, {"role":"char","data":"tail","chatId":"b"}]);
        let (_dir, mut store, intent) = stored(&database(&json!({ "messages": messages })));
        let target = intent.target;
        let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
        let source = store.lua_history_source(&target.character_id, &target.conversation_id, &lease, 2).unwrap();
        let listener = source.clone();
        let changed = json!({"role":"user","data":"after","chatId":"a"});
        store.commit(&WorkingSetCommit {
            expected_revision: target.expected_revision,
            conversations: Some(vec![ConversationMutation::ReplaceRange {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(), start: 0,
                delete_count: 1, messages: vec![changed.clone()], conversation: None, configured_index: None, patch: None,
            }]), ..Default::default()
        }).unwrap();
        assert!(matches!(store.lua_history_source(&target.character_id, &target.conversation_id, &lease, 2),
            Err(crate::persistent_store::StoreError::RevisionConflict { .. })));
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
        drop(source);
        drop(listener);
        assert_eq!(store.active_readers.active_count(), 0);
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

    #[test]
    fn review_h_pages_near_their_limit() {
        for size in [4000_usize, 6000, 7200, 7400, 7500, 7600, 7700, 7800, 7900, 7950, 8000, 8020, 8050, 8100, 8300, 9000] {
            let rows: Vec<Value> = (0..320).map(|at| json!({"role": if at % 2 == 0 { "user" } else { "char" }, "data":"x".repeat(size),
                "time": 1_700_000_000_000_u64 + at, "chatId":format!("00000000-0000-4000-8000-{at:012}")})).collect();
            let (_dir, source) = LuaHistorySource::fixture(&rows);
            source.row(319).unwrap();
            let clock = std::time::Instant::now();
            for at in 0..320 { assert_eq!(source.row(at).unwrap()["data"].as_str().unwrap().len(), size); }
            let spent = clock.elapsed();
            let reader = source.reader();
            let stored = query::message_bytes(&reader.lease.connection, &reader.lease.target.generation, &reader.character_id, &reader.conversation_id, 288..320).unwrap();
            println!("REVIEW page rows of {size}: stored page {stored} of {PAGE_BYTES}, kept {} rows, {spent:?} for 320 rows", reader.page.len());
        }
    }

    #[test]
    fn review_i_a_page_at_its_exact_limit_and_rows_above_it() {
        let filled = |extra: usize| -> Vec<Value> { (0..70).map(|at| json!({"role":"user","data":"x".repeat(if at == 5 { extra } else { 1000 }),"chatId":format!("m{at:02}")})).collect() };
        let page = |source: &LuaHistorySource| { let reader = source.reader();
            query::message_bytes(&reader.lease.connection, &reader.lease.target.generation, &reader.character_id, &reader.conversation_id, 0..32).unwrap() };
        let base = page(&LuaHistorySource::fixture(&filled(0)).1);
        for extra in [PAGE_BYTES - base - 1, PAGE_BYTES - base, PAGE_BYTES - base + 1, 3 * PAGE_BYTES] {
            let rows = filled(extra);
            let (_dir, source) = LuaHistorySource::fixture(&rows);
            let stored = page(&source);
            for at in [0, 5, 31, 32, 4, 69, 5, 6, 63, 64, 0] {
                assert_eq!(source.row(at).unwrap()["data"], rows[at]["data"], "{extra} {at}");
                assert_eq!(source.row(at).unwrap()["chatId"], rows[at]["chatId"]);
            }
            source.row(1).unwrap();
            println!("REVIEW exact page: stored {stored} of {PAGE_BYTES}, kept {}", source.reader().page.len());
            assert!(source.row(70).is_err());
        }
    }
}
