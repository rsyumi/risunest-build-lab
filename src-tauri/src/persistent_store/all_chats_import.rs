use super::{archive, commit, held_binary::HeldBinaries, lww, message_pages, PersistentStore,
    RevisionResult, StoreError, StoreResult, WorkingSetCommit};
use risunest_sync_wire::stamp::Stamp;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

fn invalid(message: &str) -> StoreError {
    StoreError::Validation { message: message.into() }
}

/// The job owns the scratch file. Close SQLite before removing it on Windows.
pub(crate) struct StagedChats {
    scratch: Connection,
    _file: tempfile::NamedTempFile,
    count: i64,
    open_chat: Option<String>,
    single_chat: bool,
    message_count: i64,
    last_time: Option<i64>,
}

impl StagedChats {
    pub(crate) fn new(directory: &Path) -> StoreResult<Self> {
        // Android's bundled SQLite keeps empty-filename databases in memory.
        let file = tempfile::NamedTempFile::new_in(directory)?;
        let scratch = crate::sqlite_open::open(file.path())?;
        scratch.execute_batch("PRAGMA journal_mode=OFF;
            CREATE TABLE chats (position INTEGER PRIMARY KEY, detail TEXT, messages INTEGER, last_time INTEGER, id TEXT NOT NULL);
            CREATE TABLE pages (chat INTEGER, start INTEGER, body TEXT, PRIMARY KEY(chat,start)) WITHOUT ROWID;
            CREATE TABLE folders (detail TEXT);
            BEGIN")?;
        Ok(Self { scratch, _file: file, count: 0, open_chat: None, single_chat: false, message_count: 0, last_time: None })
    }

    /// Only a newly generated job ID may be reserved for navigation, never an ID from the file.
    pub(crate) fn begin_single_chat(&mut self, job_id: String) -> StoreResult<()> {
        if self.count != 0 { return Err(invalid("Expected a single imported chat")); }
        self.begin_with_id(job_id)?;
        self.single_chat = true;
        Ok(())
    }

    pub(crate) fn begin_chat(&mut self) -> StoreResult<String> {
        // Swipe groups need the final conversation ID before the first page is staged.
        let id = Uuid::new_v4().to_string();
        self.begin_with_id(id.clone())?;
        Ok(id)
    }

    fn begin_with_id(&mut self, id: String) -> StoreResult<()> {
        if self.single_chat { return Err(invalid("Expected a single imported chat")); }
        if self.open_chat.is_some() { return Err(invalid("Previous imported chat is incomplete")); }
        self.open_chat = Some(id);
        self.message_count = 0;
        self.last_time = None;
        Ok(())
    }

    pub(crate) fn push_messages(&mut self, rows: &[Value]) -> StoreResult<()> {
        if self.open_chat.is_none() { return Err(invalid("Imported messages require a chat")); }
        if let Some(last) = rows.last() {
            self.scratch.prepare_cached("INSERT INTO pages VALUES(?1,?2,?3)")?
                .execute(params![self.count, self.message_count, serde_json::to_string(rows)?])?;
            self.message_count += rows.len() as i64;
            self.last_time = last.get("time").and_then(Value::as_i64);
        }
        Ok(())
    }

    pub(crate) fn finish_chat(&mut self, detail: Value) -> StoreResult<()> {
        let id = self.open_chat.as_deref().ok_or_else(|| invalid("Invalid imported chat detail"))?;
        if detail.get("name").and_then(Value::as_str).is_none() || detail.get("message").is_some() {
            return Err(invalid("Invalid imported chat detail"));
        }
        self.scratch.prepare_cached("INSERT INTO chats VALUES(?1,?2,?3,?4,?5)")?
            .execute(params![self.count, serde_json::to_string(&detail)?, self.message_count, self.last_time, id])?;
        self.count += 1;
        self.open_chat = None;
        Ok(())
    }

    pub(crate) fn push_folder(&mut self, folder: Value) -> StoreResult<()> {
        if folder.get("id").and_then(Value::as_str).is_none() {
            return Err(invalid("Invalid imported chat folder"));
        }
        self.scratch.prepare_cached("INSERT INTO folders VALUES(?1)")?.execute([serde_json::to_string(&folder)?])?;
        Ok(())
    }

    fn append_folders(&self, existing: &mut Vec<Value>, check: &impl Fn() -> StoreResult<()>)
        -> StoreResult<HashMap<String, String>> {
        let existing_ids: HashSet<String> = existing.iter().filter_map(|f| f["id"].as_str().map(str::to_owned)).collect();
        let mut remapped = HashMap::new();
        let mut query = self.scratch.prepare("SELECT detail FROM folders ORDER BY rowid")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            check()?;
            let mut folder: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
            let id = folder["id"].as_str().ok_or_else(|| invalid("Invalid imported chat folder"))?;
            if existing_ids.contains(id) {
                let new_id = Uuid::new_v4().to_string();
                remapped.insert(id.to_owned(), new_id.clone());
                folder["id"] = Value::String(new_id);
            }
            existing.push(folder);
        }
        Ok(remapped)
    }

    fn insert_chats(&self, tx: &Transaction<'_>, generation: &str, character: &str,
        remapped: &HashMap<String, String>, header: &lww::Header, stamp: &Stamp,
        check: &impl Fn() -> StoreResult<()>) -> StoreResult<()> {
        let mut query = self.scratch.prepare("SELECT position,detail,messages,last_time,id FROM chats ORDER BY position")?;
        let mut page_query = self.scratch.prepare("SELECT start,body FROM pages WHERE chat=?1 ORDER BY start")?;
        let mut chats = query.query([])?;
        while let Some(row) = chats.next()? {
            check()?;
            let position: i64 = row.get(0)?;
            let mut detail: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let id: String = row.get(4)?;
            let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM conversations
                WHERE generation=?1 AND character_id=?2 AND conversation_id=?3)",
                params![generation, character, id], |row| row.get(0))?;
            if exists { return Err(invalid("Imported chat ID already exists")); }
            detail["id"] = Value::String(id.clone());
            if let Some(folder) = detail["folderId"].as_str().filter(|id| !id.is_empty()).and_then(|id| remapped.get(id)) {
                detail["folderId"] = Value::String(folder.clone());
            }
            let last_time = row.get::<_,Option<i64>>(3)?.map(Value::from);
            let recent = commit::conversation_recent_at(&detail, last_time.as_ref());
            let name = detail["name"].as_str().ok_or_else(|| invalid("Invalid imported chat name"))?;
            commit::put_conversation_record(tx, generation, character, &id, position, recent, name,
                row.get(2)?, &serde_json::to_string(&detail)?)?;
            let mut pages = page_query.query([position])?;
            while let Some(page) = pages.next()? {
                check()?;
                let messages: Vec<Value> = serde_json::from_str(&page.get::<_, String>(1)?)?;
                commit::insert_messages(tx, generation, character, &id, page.get(0)?, &messages, &HeldBinaries::default())?;
            }
            message_pages::stage_conversation_pages(tx, generation, character, &id, check)?;
            commit::record_new_conversation(tx, generation, character, &id, header, stamp)?;
        }
        Ok(())
    }
}

impl PersistentStore {
    pub(crate) fn import_all_chats<G>(&mut self, stage: &StagedChats, character_id: &str,
        expected_revision: i64, expected_generation: &str, source_sha256: &[u8; 32], check_cancelled: impl Fn() -> StoreResult<()>,
        hold: impl FnOnce() -> StoreResult<G>) -> StoreResult<RevisionResult> {
        if stage.open_chat.is_some() { return Err(invalid("Imported chat is incomplete")); }
        check_cancelled()?;
        let admission = self.acquire_intent_admission()?;
        self.recover_intents_holding(false, &admission)?;
        let header = lww::Header { binding_authority: self.lww_binding_authority()?, request_id: Uuid::new_v4().to_string() };
        let stamp = self.reserve_commit_only_stamp(&header)?;
        let digest = risunest_sync_wire::hash(&serde_json::to_vec(&(
            "all-chats-import", expected_generation, expected_revision, character_id, hex::encode(source_sha256),
        ))?);
        let device = Transaction::new_unchecked(self.device_store()?.connection(), TransactionBehavior::Immediate)?;
        if lww::authority(&device)? != header.binding_authority { return Err(invalid("Library binding changed")); }
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let result = commit::apply_incremental(&tx, expected_revision, |_, generation| {
            if generation != expected_generation { return Err(invalid("Selected library changed")); }
            check_cancelled()
        }, |tx, generation, ()| {
            let (folders, selected, archived): (Option<String>, Option<i64>, Option<String>) = tx.query_row(
                "SELECT detail -> '$.chatFolders', CASE WHEN json_type(detail,'$.chatPage')='integer'
                        THEN detail ->> '$.chatPage' END, archived_object
                 FROM characters WHERE generation=?1 AND character_id=?2",
                params![generation, character_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?
                .ok_or_else(|| invalid("Selected character is missing"))?;
            if archived.is_some() { return Err(archive::archived_error(character_id)); }
            let mut folders: Vec<Value> = serde_json::from_str(folders.as_deref().unwrap_or("[]"))?;
            let target = WorkingSetCommit::default();
            let orders = BTreeSet::from([character_id.to_owned()]);
            let capture = commit::LocalCapture::begin(tx, generation, &target, &[], orders)?;
            let remapped = stage.append_folders(&mut folders, &check_cancelled)?;
            let count: i64 = tx.query_row("SELECT COUNT(*) FROM conversations WHERE generation=?1 AND character_id=?2",
                params![generation, character_id], |row| row.get(0))?;
            let selected = selected.filter(|index| (0..count).contains(index)).map(|index| index + stage.count);
            tx.execute("UPDATE conversations SET configured_index=configured_index+?3 WHERE generation=?1 AND character_id=?2",
                params![generation, character_id, stage.count])?;
            stage.insert_chats(tx, generation, character_id, &remapped, &header, &stamp, &check_cancelled)?;
            tx.execute("UPDATE characters SET detail=json_set(CASE WHEN ?4 IS NULL THEN detail
                ELSE json_set(detail,'$.chatPage',?4) END,'$.chatFolders',json(?3))
                WHERE generation=?1 AND character_id=?2",
                params![generation, character_id, serde_json::to_string(&folders)?, selected])?;
            commit::refresh_character_summary(tx, generation, character_id)?;
            capture.record(tx, generation, &header, &stamp)?;
            check_cancelled()
        })?;
        tx.execute("INSERT INTO lww_requests(request_id,digest,revision) VALUES(?1,?2,?3)",
            params![header.request_id, digest, result.revision])?;
        let _publication = hold()?;
        tx.commit()?;
        Ok(result)
    }
}
