use super::{active_generation, commit, lww, message_pages, query, record_fields, PersistentStore, StoreError, StoreResult, WorkingSetCommit};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use uuid::Uuid;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DuplicateChatResult {
    pub(crate) revision: i64,
    pub(crate) conversation_id: String,
}

fn invalid(message: &str) -> StoreError {
    StoreError::Validation { message: message.to_owned() }
}

fn copy_base(name: &str) -> &str {
    let base = name.strip_suffix(')').and_then(|name| name.rsplit_once('(')).and_then(|(base, suffix)| {
        let kind = match suffix.split_once(' ') {
            Some((kind, digits)) if !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit()) => kind,
            None => suffix,
            _ => return None,
        };
        matches!(kind, "Copy" | "Branch").then_some(base)
    }).unwrap_or(name);
    base.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
}

fn copy_name(tx: &Transaction<'_>, generation: &str, character: &str, source: &str) -> StoreResult<String> {
    let base = copy_base(source);
    let prefix = format!("{base} (Copy");
    let mut query = tx.prepare("SELECT name FROM conversations WHERE generation=?1 AND character_id=?2
        AND instr(CAST(name AS BLOB),CAST(?3 AS BLOB))=1")?;
    let names = query.query_map(params![generation, character, prefix], |row| row.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    let mut name = format!("{prefix})");
    let mut index = 1;
    while names.contains(&name) {
        index += 1;
        name = format!("{prefix} {index})");
    }
    Ok(name)
}

fn copy_messages(tx: &Transaction<'_>, generation: &str, character: &str, source: &str,
    target: &str, count: i64) -> StoreResult<()> {
    // An INSERT ... SELECT from the same table can spool all selected values before writing.
    // Restrict each statement to one indexed row, even when SQLite keeps temporary tables in RAM.
    let mut copy = tx.prepare("INSERT INTO messages
        (generation,character_id,conversation_id,message_index,message_id,value,canonical_hash,canonical_size)
        SELECT generation,character_id,?4,message_index,message_id,value,canonical_hash,canonical_size
        FROM messages WHERE generation=?1 AND character_id=?2 AND conversation_id=?3 AND message_index=?5")?;
    for index in 0..count {
        if copy.execute(params![generation, character, source, target, index])? != 1 {
            return Err(invalid("duplicate-chat-incomplete-source"));
        }
    }
    let copied_manifest = tx.execute("INSERT INTO message_page_manifests (generation,character_id,conversation_id,body)
        SELECT generation,character_id,?4,body FROM message_page_manifests
        WHERE generation=?1 AND character_id=?2 AND conversation_id=?3", params![generation, character, source, target])?;
    if copied_manifest == 0 {
        message_pages::stage_conversation_pages(tx, generation, character, target, &|| Ok(()))?;
    } else {
        tx.execute("INSERT INTO message_page_indexes (generation,character_id,conversation_id,page_start,message_count,hash,byte_length)
            SELECT generation,character_id,?4,page_start,message_count,hash,byte_length FROM message_page_indexes
            WHERE generation=?1 AND character_id=?2 AND conversation_id=?3", params![generation, character, source, target])?;
    }
    Ok(())
}

fn duplicate(tx: &Transaction<'_>, generation: &str, character: &str, source: &str,
    header: &lww::Header, stamp: &risunest_sync_wire::stamp::Stamp) -> StoreResult<()> {
    let target = &header.request_id;
    let (source_name, count, recent_at, conversation_count): (String, i64, i64, i64) = tx.query_row(
        "SELECT c.name,c.message_count,c.recent_at,owner.conversation_count FROM conversations c JOIN characters owner
         ON owner.generation=c.generation AND owner.character_id=c.character_id
         WHERE c.generation=?1 AND c.character_id=?2 AND c.conversation_id=?3 AND owner.archived_object IS NULL",
        params![generation, character, source], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).optional()?
        .ok_or_else(|| invalid("duplicate-chat-source-missing"))?;
    let key = lww::unit_key(&["exists", "conversation", character, target])?;
    if lww::read_unit(tx, &key)?.is_some() || lww::parent_status(tx, &key)? == "retired" {
        return Err(invalid("duplicate-chat-id-exists"));
    }
    let name = copy_name(tx, generation, character, &source_name)?;
    let order = WorkingSetCommit::default();
    let capture = commit::LocalCapture::begin(tx, generation, &order, &[], BTreeSet::from([character.to_owned()]))?;
    tx.execute("UPDATE conversations SET configured_index=configured_index+1 WHERE generation=?1 AND character_id=?2",
        params![generation, character])?;
    let detail = query::record_body(tx, generation, query::conversation_owner(character, source))?;
    let detail: String = tx.query_row("SELECT json_set(?1,'$.id',?2,'$.name',?3)", params![detail, target, name], |row| row.get(0))?;
    commit::put_conversation_record(tx, generation, character, target, 0, recent_at, &name, count, detail.as_bytes())?;
    copy_messages(tx, generation, character, source, target, count)?;
    let owner = query::character_owner(character);
    let page = commit::record_field(tx, generation, owner, "chatPage")?.map(|value| serde_json::from_slice::<Value>(&value)).transpose()?
        .and_then(|value| value.as_i64()).filter(|page| (0..conversation_count).contains(page)).map_or(1, |page| page + 1);
    record_fields::write_catalog_fields(tx, generation, owner, [("chatPage", Some(page.to_string().as_bytes()))])?;
    commit::refresh_character_summary(tx, generation, character)?;
    commit::record_new_conversation(tx, generation, character, target, header, stamp)?;
    capture.record(tx, generation, header, stamp)
}

fn prior_revision(db: &Connection, id: &str, digest: &str) -> StoreResult<Option<i64>> {
    let receipt: Option<(String, i64)> = db.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1",
        [id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    match receipt {
        Some((previous, revision)) if previous == digest => Ok(Some(revision)),
        Some(_) => Err(invalid("request-id-integrity")),
        None => Ok(None),
    }
}

impl PersistentStore {
    pub(crate) fn duplicate_chat(&mut self, character: &str, source: &str, expected_revision: i64,
        generation: &str, request_id: &str) -> StoreResult<DuplicateChatResult> {
        let uuid = Uuid::parse_str(request_id).map_err(|_| invalid("invalid-duplicate-chat-id"))?;
        if uuid.get_version_num() != 4 || uuid.to_string() != request_id {
            return Err(invalid("invalid-duplicate-chat-id"));
        }
        let admission = self.acquire_intent_admission()?;
        self.recover_intents_holding(false, &admission)?;
        let header = lww::Header { request_id: request_id.to_owned(), binding_authority: self.lww_binding_authority()? };
        let digest = risunest_sync_wire::hash(&serde_json::to_vec(&(
            "duplicate-chat", header.binding_authority, generation, expected_revision, character, source,
        ))?);
        let result = |revision| DuplicateChatResult { revision, conversation_id: request_id.to_owned() };
        {
            let view = self.connection.unchecked_transaction()?;
            if active_generation(&view)? != generation { return Err(invalid("duplicate-chat-library-changed")); }
            if let Some(revision) = prior_revision(&view, request_id, &digest)? { return Ok(result(revision)); }
        }
        let stamp = self.reserve_commit_only_stamp(&header)?;
        let device = Transaction::new_unchecked(self.device_store()?.connection(), TransactionBehavior::Immediate)?;
        if lww::authority(&device)? != header.binding_authority { return Err(invalid("binding-authority-changed")); }
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let committed = commit::apply_incremental(&tx, expected_revision, |_, active| {
            if active != generation { return Err(invalid("duplicate-chat-library-changed")); }
            Ok(())
        }, |tx, generation, ()| duplicate(tx, generation, character, source, &header, &stamp))?;
        tx.execute("INSERT INTO lww_requests(request_id,digest,revision) VALUES(?1,?2,?3)",
            params![request_id, digest, committed.revision])?;
        tx.commit()?;
        Ok(result(committed.revision))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistent_store::ConversationMutation;
    use serde_json::json;
    use tempfile::TempDir;

    fn open_source() -> (TempDir, PersistentStore, String, i64) {
        let directory = TempDir::new().unwrap();
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let mut golden: Value = serde_json::from_str(include_str!(
            "../../../src/ts/storage/tests/fixtures/allChatsExportGolden.json"
        )).unwrap();
        let mut characters = golden["database"].as_object_mut().unwrap().shift_remove("characters").unwrap();
        let character = &mut characters[0];
        let messages = character["chats"][0]["message"].as_array_mut().unwrap();
        messages.extend((0..333).map(|i| json!({"role":"user","chatId":format!("duplicate-row-{i}"),
            "data":format!("row {i}"),"extension":[i,null],"time":i})));
        character["chats"][0]["name"] = json!("\u{feff}First chat (Branch 7)");
        character["chats"][0]["scriptstate"] = json!({"$mood":"calm","$turns":3,"$flags":[true,null]});
        character["chats"][0]["hypaV3Data"] = json!({"summaries":[{"text":"Synthetic summary","chatMemos":["duplicate-row-1"],"isImportant":true}],"categories":[]});
        for suffix in ["Copy", "Copy 3"] {
            character["chats"].as_array_mut().unwrap().push(json!({
                "id":suffix, "name":format!("First chat ({suffix})"), "message":[]
            }));
        }
        let generation = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&generation, &golden["database"]).unwrap();
        store.replace_put_presets(&generation, &[]).unwrap();
        store.replace_add_characters(&generation, characters.as_array().unwrap()).unwrap();
        let revision = store.replace_commit(&generation, Some(0)).unwrap().revision;
        store.seed_previous_binding();
        (directory, store, generation, revision)
    }

    const CHARACTER: &str = "synthetic-all-chats-owner";

    #[test]
    fn duplicate_chat_keeps_paged_content_bindings_and_order_after_reopen() {
        let (directory, mut store, generation, revision) = open_source();
        let original = store.materialize(None).unwrap();
        let old = &original["characters"][0];
        let source = &old["chats"][0];
        assert_eq!(old["chats"][1]["id"], "chat-a");
        // Released stores can lack cached manifests. The second copy uses the first copy's cached pages.
        let tx = store.connection.transaction().unwrap();
        message_pages::forget_pages(&tx, &generation, CHARACTER, "chat-z").unwrap();
        tx.commit().unwrap();
        let id = Uuid::new_v4().to_string();
        let copied = store.duplicate_chat(CHARACTER, "chat-z", revision, &generation, &id).unwrap();
        let id2 = Uuid::new_v4().to_string();
        let next = store.duplicate_chat(CHARACTER, &id, copied.revision, &generation, &id2).unwrap();
        drop(store);
        let store = PersistentStore::open(directory.path()).unwrap();
        let reopened = store.materialize(None).unwrap();
        let character = &reopened["characters"][0];
        let chats = character["chats"].as_array().unwrap();
        assert_eq!(&chats[2..], old["chats"].as_array().unwrap());
        assert_eq!(character["chatPage"], 3);
        assert_eq!(chats[3]["id"], "chat-a");
        assert_eq!(character["chatFolders"], old["chatFolders"]);
        for (chat, copy_id, name) in [(&chats[0], &id2, "First chat (Copy 4)"), (&chats[1], &id, "First chat (Copy 2)")] {
            assert_eq!(chat["name"], name);
            let mut expected = source.clone();
            expected["id"] = json!(copy_id);
            expected["name"] = json!(name);
            assert_eq!(chat, &expected);
        }
        let pages = message_pages::load_pages(&store.connection, &generation, CHARACTER, &id).unwrap();
        assert!(pages.len() >= 2);
        assert_eq!(pages, message_pages::load_pages(&store.connection, &generation, CHARACTER, &id2).unwrap());
        let outbox = store.lww_read_outbox(store.lww_binding_authority().unwrap(), 4096).unwrap();
        for parts in [vec!["exists","conversation",CHARACTER,&id2], vec!["conversation",CHARACTER,&id2,"name"],
            vec!["conversation",CHARACTER,&id2,"folderId"], vec!["conversation",CHARACTER,&id2,"scriptstate"],
            vec!["conversation",CHARACTER,&id2,"hypaV3Data"], vec!["messages",CHARACTER,&id2],
            vec!["order","conversations",CHARACTER]] {
            let key = lww::unit_key(&parts).unwrap();
            assert!(outbox.entries.iter().any(|entry| entry.key == key && entry.version == id2));
        }
        assert_eq!(store.revision().unwrap(), next.revision);
    }

    #[test]
    fn duplicate_chat_retries_exactly_and_rejects_stale_or_missing_sources() {
        let (_directory, mut store, generation, revision) = open_source();
        crate::persistent_store::tests::edit_record_body(&mut store, query::character_owner(CHARACTER), |body| { body.remove("chatPage"); });
        let id = Uuid::new_v4().to_string();
        assert!(matches!(store.duplicate_chat(CHARACTER, "chat-z", revision - 1, &generation, &id),
            Err(StoreError::RevisionConflict { .. })));
        assert!(store.duplicate_chat(CHARACTER, "chat-z", revision, "replaced", &id).is_err());
        let copied = store.duplicate_chat(CHARACTER, "chat-z", revision, &generation, &id).unwrap();
        assert_eq!(copied.revision, revision + 1);
        assert_eq!(copied.conversation_id, id);
        let copied_state = store.materialize(None).unwrap();
        assert_eq!(copied_state["characters"][0]["chatPage"], 1);
        assert_eq!(copied_state["characters"][0]["chats"][1]["id"], "chat-z");
        let deleted = store.commit(&WorkingSetCommit {
            expected_revision: copied.revision, conversations: Some(vec![ConversationMutation::Delete {
                character_id: CHARACTER.into(), conversation_id: "chat-z".into(),
            }]), ..Default::default()
        }).unwrap();
        let before = store.materialize(None).unwrap();
        // An ordinary receipt answers retries for as long as the process runs.
        let mut store = store.open_native_job_store().unwrap();
        assert!(store.duplicate_chat(CHARACTER, "chat-z", deleted.revision, &generation, &Uuid::new_v4().to_string()).is_err());
        assert!(store.duplicate_chat(CHARACTER, "chat-a", revision, &generation, &id).is_err());
        let replay = store.duplicate_chat(CHARACTER, "chat-z", revision, &generation, &id).unwrap();
        assert_eq!(replay.revision, copied.revision);
        assert_eq!(replay.conversation_id, id);
        assert_eq!(store.revision().unwrap(), deleted.revision);
        assert_eq!(store.materialize(None).unwrap(), before);
    }
}
