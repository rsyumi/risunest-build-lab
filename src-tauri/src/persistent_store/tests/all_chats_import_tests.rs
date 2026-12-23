use super::*;
use crate::{
    native_file_jobs::all_chats_import::stage_canonical_all_chats,
    persistent_store::{all_chats_import::StagedChats, export::write_chats_json, message_pages, ReadTarget},
};
use std::cell::Cell;

fn source() -> (tempfile::TempDir, PersistentStore, Vec<u8>) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    store.seed_previous_binding();
    let generation = stage_root(&mut store, "Synthetic import");
    let messages: Vec<Value> = (0..649).map(|index| json!({
        "role": "user", "data": format!("row {index}"), "time": index,
        "chatId":format!("message-{index}"), "nested-extension":{"order":[index, null]},
    })).collect();
    store.replace_put_presets(&generation, &[]).unwrap();
    store.replace_add_characters(&generation, &[
        json!({"chaId":"source", "name":"Source", "type":"character", "chatPage":0,
            "chatFolders":[{"id":"duplicate","name":"Imported","extra":false},{"id":"new","name":"New"}],
            "chats":[{"id":"long","name":"Long","folderId":"duplicate","message":messages,"extra":[1,null]},
                     {"id":"short","name":"","folderId":"new","message":[],"other":true}]}),
        json!({"chaId":"destination","name":"Destination","type":"character","chatPage":1,
            "chatFolders":[{"id":"duplicate","name":"Existing"}],
            "chats":[{"id":"first","name":"First","message":[]},
                     {"id":"selected","name":"Selected","message":[{"role":"char","data":"kept"}]}]}),
    ]).unwrap();
    let revision = store.replace_commit(&generation, Some(0)).unwrap().revision;
    let mut exported = Vec::new();
    write_chats_json(&store.connection, &ReadTarget { generation, revision }, "source", None, &mut exported, &|| false).unwrap();
    (directory, store, exported)
}

fn parsed(directory: &Path, exported: &[u8]) -> StagedChats {
    let mut stage = StagedChats::new(directory).unwrap();
    assert!(stage_canonical_all_chats(exported, &mut stage).unwrap());
    stage
}

#[test]
fn exported_chats_round_trip_with_collision_and_reopen() {
    let (directory, mut store, exported) = source();
    let original = store.materialize(None).unwrap();
    let revision = store.revision().unwrap();
    let generation = store.library_identity().unwrap();
    let digest = Sha256::digest(&exported).into();
    let parsed = parsed(directory.path(), &exported);
    let committed = store.import_all_chats(&parsed, "destination", revision, &generation, &digest, || Ok(()), || Ok(())).unwrap();
    assert_eq!(committed.revision, revision + 1);
    drop(store);
    // The next process start forgets this import's receipt, which is read below.
    let store = PersistentStore::open_at_start_or_reopen(directory.path(), false).unwrap();
    let reopened = store.materialize(None).unwrap();
    assert_eq!(original["characters"][0], reopened["characters"][0]);
    let previous = &original["characters"][1];
    let character = &reopened["characters"][1];
    let actual = character["chats"].as_array().unwrap();
    let folders = character["chatFolders"].as_array().unwrap();
    assert_eq!(folders.len(), 3);
    assert_eq!(folders[0], previous["chatFolders"][0]);
    let remapped = folders[1]["id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(remapped).is_ok());
    assert_eq!(folders[1], json!({"id":remapped,"name":"Imported","extra":false}));
    assert_eq!(folders[2], json!({"id":"new","name":"New"}));
    assert_eq!(actual.len(), 4);
    assert_eq!(&actual[2..], previous["chats"].as_array().unwrap());
    assert_eq!(character["chatPage"], 3);
    assert_eq!(actual[3]["id"], "selected");
    let expected: Value = serde_json::from_slice(&exported).unwrap();
    for (position, folder) in [remapped, "new"].iter().enumerate() {
        let id = actual[position]["id"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok());
        assert_ne!(actual[position]["id"], expected["data"][position]["id"]);
        let mut chat = expected["data"][position].clone();
        chat["id"] = json!(id);
        chat["folderId"] = json!(folder);
        assert_eq!(actual[position], chat);
    }
    let id = actual[0]["id"].as_str().unwrap();
    assert!(message_pages::load_pages(&store.connection, &generation, "destination", id).unwrap().len() >= 2);
    let outbox = store.lww_read_outbox(store.lww_binding_authority().unwrap(), 4096).unwrap();
    let unit = |parts: &[&str]| {
        let key = crate::persistent_store::lww::unit_key(parts).unwrap();
        outbox.entries.iter().find(|entry| entry.key == key).unwrap()
    };
    let messages = unit(&["messages", "destination", id]);
    assert_eq!(messages.version, unit(&["order", "conversations", "destination"]).version);
    assert_eq!(messages.version, unit(&["exists", "conversation", "destination", id]).version);
    let receipt: i64 = store.connection.query_row("SELECT revision FROM lww_requests WHERE request_id=?1",
        [&messages.version], |row| row.get(0)).unwrap();
    assert_eq!(receipt, committed.revision);
    assert_eq!(store.revision().unwrap(), committed.revision);
}

#[test]
fn failed_import_does_not_publish() {
    let (directory, mut store, exported) = source();
    let before = store.materialize(None).unwrap();
    let binding = store.lww_binding_authority().unwrap();
    let prior_outbox = store.lww_read_outbox(binding, 4096).unwrap().entries;
    let revision = store.revision().unwrap();
    let generation = store.library_identity().unwrap();
    let digest = Sha256::digest(&exported).into();
    let job = tempfile::tempdir().unwrap();
    let stage = parsed(job.path(), &exported);
    let scratch = fs::read_dir(job.path()).unwrap().next().unwrap().unwrap().path();
    let mut signature = [0u8; 16];
    fs::File::open(&scratch).unwrap().read_exact(&mut signature).unwrap();
    assert_eq!(&signature, b"SQLite format 3\0");
    let cancelled = || StoreError::Validation { message: "synthetic cancellation".into() };
    assert!(matches!(store.import_all_chats(&stage,"destination", revision - 1, &generation, &digest, || Ok(()), || Ok(())),
        Err(StoreError::RevisionConflict { .. })));
    assert!(store.import_all_chats(&stage, "destination", revision, "other-library", &digest, || Ok(()), || Ok(())).is_err());
    assert!(store.import_all_chats(&stage, "absent", revision, &generation, &digest, || Ok(()), || Ok(())).is_err());
    let ticks = Cell::new(0);
    let result = store.import_all_chats(&stage, "destination", revision, &generation, &digest, || {
        ticks.set(ticks.get() + 1);
        if ticks.get() == 100 { return Err(cancelled()); }
        Ok(())
    }, || Ok(()));
    assert_eq!(result.unwrap_err().to_string(), "synthetic cancellation");
    let result = store.import_all_chats(&stage, "destination", revision, &generation, &digest, || Ok(()), || Err::<(), _>(cancelled()));
    assert_eq!(result.unwrap_err().to_string(), "synthetic cancellation");
    drop(stage);
    assert!(fs::read_dir(job.path()).unwrap().next().is_none());
    drop(store);
    let store = PersistentStore::open(directory.path()).unwrap();
    assert_eq!(store.revision().unwrap(), revision);
    assert_eq!(store.materialize(None).unwrap(), before);
    assert_eq!(store.lww_read_outbox(binding, 4096).unwrap().entries, prior_outbox);
}
