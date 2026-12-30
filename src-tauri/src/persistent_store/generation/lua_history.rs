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
        #[cfg(test)]
        self.review_point("before the reader moves");
        let reader = self.revision_leases.remove(lease).ok_or(super::StoreError::SnapshotReleased)?;
        #[cfg(test)]
        self.review_point("after the reader moved");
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

    #[test]
    fn review_h_pages_near_their_limit() {
        for size in [4000_usize, 6000, 7200, 7400, 7500, 7600, 7700, 7800, 7900, 7950, 8000, 8020, 8050, 8100, 8300, 9000] {
            let rows: Vec<Value> = (0..320).map(|at| json!({"role": if at % 2 == 0 { "user" } else { "char" }, "data":"x".repeat(size),
                "time": 1_700_000_000_000_u64 + at, "chatId":format!("00000000-0000-4000-8000-{at:012}")})).collect();
            let (_dir, source) = LuaHistorySource::fixture(&rows);
            source.row(319).unwrap();
            let clock = std::time::Instant::now();
            for at in 0..320 { assert_eq!(source.row(at).unwrap()["chatId"], rows[at]["chatId"]); }
            let spent = clock.elapsed();
            let clock = std::time::Instant::now();
            for at in (0..320).rev() { assert_eq!(source.row(at).unwrap()["chatId"], rows[at]["chatId"]); }
            println!("REVIEW page rows of {size} backwards: {:?}", clock.elapsed());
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

    /// Rows whose decoded size is many times their stored size, mixed sizes, and every order of reading.
    #[test]
    fn review_n_decoded_pages_larger_than_stored() {
        let plain = |at: usize, size: usize| json!({"role":"user","data":"x".repeat(size),"chatId":format!("m{at}")});
        let dense = |at: usize, count: usize| json!({"role":"user","data":format!("d{at}"),"chatId":format!("m{at}"),"extra":vec![1; count]});
        let sets: Vec<(&str, Vec<Value>)> = vec![
            ("dense", (0..100).map(|at| dense(at, 3000)).collect()),
            ("one dense row above the page", (0..100).map(|at| if at == 40 { dense(at, 60_000) } else { plain(at, 1000) }).collect()),
            ("mixed", (0..100).map(|at| if at % 5 == 0 { dense(at, 2000 + at * 40) } else { plain(at, at * 97 % 9000) }).collect()),
            ("small", (0..100).map(|at| plain(at, 10)).collect()),
        ];
        for (name, rows) in sets {
            let (_dir, source) = LuaHistorySource::fixture(&rows);
            let mut most = 0;
            let mut next = 7_usize;
            let orders: [(&str, Vec<usize>); 4] = [("forwards", (0..100).collect()), ("backwards", (0..100).rev().collect()),
                ("twice each", (0..100).flat_map(|at| [at, at]).collect()), ("scattered", (0..600).map(|_| { next = (next * 61 + 17) % 100; next }).collect())];
            for (order, list) in orders {
                let clock = std::time::Instant::now();
                let count = list.len();
                for at in list {
                    assert_eq!(source.row(at).unwrap()["chatId"], rows[at]["chatId"], "{name} {order} {at}");
                    let reader = source.reader();
                    for (place, row) in reader.page.iter().enumerate() { assert_eq!(row["chatId"], rows[reader.page_start + place]["chatId"], "{name} {order} {at} {place}"); }
                    let kept = reader.page.iter().map(|row| owned_value_bytes(row)).sum::<usize>();
                    assert!(kept <= PAGE_BYTES);
                    most = most.max(kept);
                }
                println!("REVIEW decoded {name} {order}: {count} reads in {:?}, most kept {most}", clock.elapsed());
            }
        }
    }
}
