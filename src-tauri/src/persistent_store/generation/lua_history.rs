//! Older messages exposed to Lua, outside the suffix prepared for a prompt.

use super::{invalid, partial_rows::{read_row, read_size}, query, PersistentStore, StoreResult, MAX_HISTORY_BYTES};
use super::super::{checkpoint_after_detached_release, script_access::owned_value_bytes, snapshot::{ActiveReaderRegistry, RevisionReadLease}};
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

    #[test]
    fn a_wait_switches_every_reader_to_the_new_revision_and_prefix_length() {
        let messages = json!([{"role":"user","data":"before","chatId":"a"}, {"role":"char","data":"tail","chatId":"b"}]);
        let (_dir, mut store, intent) = stored(&database(&json!({ "messages": messages })));
        let target = intent.target;
        let lease = store.acquire_revision(target.expected_revision).unwrap().lease;
        let source = store.take_lua_history_source(&target.character_id, &target.conversation_id, &lease, 2).unwrap();
        let listener = source.clone();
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
