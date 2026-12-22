//! Throwaway checks for a review. Never merged.
use super::*;
use crate::persistent_store::receive_batches::{self as batches, Source};

fn kernel_receive(store: &mut PersistentStore, id: &str, cursor: u64, changes: Vec<Change>) {
    let header = Header { binding_authority: store.lww_binding_authority().unwrap(), request_id: id.into() };
    store.lww_stage_receive_source(&StageReceive {
        header: header.clone(), changes,
        progress: Progress { kind: "external".into(), cursor: cursor.into(), writer_id: Some(stamp(1).writer_id) },
        admitted_time_upper_ms: u64::MAX.into(),
    }).unwrap();
    let cap = begin_kernel_from(store, Source::Staged { header: header.clone() });
    assert_eq!(seal_kernel(store, &cap), batches::Outcome::Processed);
    let roots = store.read_native_receive_state(&cap).unwrap().roots.unwrap();
    let lease = store.acquire_revision(store.revision().unwrap()).unwrap().lease;
    let projection = store.read_native_receive_evidence(&lease).unwrap();
    store.release_revision(&lease).unwrap();
    store.acknowledge_native_receive_delivery(&batches::DeliveryRequest { capability: cap.clone(), roots: roots.clone(), projection }).unwrap();
    store.lww_finish_native_receive(&header, &cap).unwrap();
    assert!(matches!(store.retire_native_receive(None, &batches::RetireRequest { capability: cap.clone(), roots }).unwrap(), batches::RetireResult::Retired));
    while !store.cleanup_native_receive(&cap).unwrap() {}
}

fn restored_before_its_character(native: bool, same_page: bool) -> (bool, Option<Value>, Vec<(String, String)>) {
    let (_source_directory, mut source) = store();
    let (_directory, mut target) = store();
    create_conversation(&mut source, "char", "chat");
    clear_outbox(&mut source);
    source.archive_character("char", source.revision().unwrap(), 10).unwrap();
    copy_objects(&source, &target);
    let archive = source.lww_read_outbox(0.into(), 100).unwrap().entries.into_iter()
        .find(|entry| entry.key.components()[0] == "archive").unwrap();
    let mut pages = vec![
        vec![Change { key: archive.key.clone(), stamp: stamp(10), value: archive.value.clone() }],
        vec![Change { key: archive.key.clone(), stamp: stamp(20), value: UnitValue::Deleted }],
        vec![change(&["exists", "character", "char"], 5, serde_json::json!({"type":"character"})),
            change(&["character", "char", "name"], 5, serde_json::json!("sender-name")),
            change(&["exists", "conversation", "char", "chat"], 5, serde_json::json!(true))],
        vec![change(&["root", "language"], 30, serde_json::json!("later"))],
    ];
    if same_page {
        let restore = pages.remove(1);
        pages[1].splice(0..0, restore);
    }
    for (index, changes) in pages.drain(..).enumerate() {
        let id = format!("page-{index}");
        if native { kernel_receive(&mut target, &id, index as u64 + 1, changes); }
        else { receive(&mut target, &id, changes, vec![]); }
    }
    if native {
        let cap = begin_kernel(&mut target);
        assert_eq!(seal_kernel(&target, &cap), batches::Outcome::Processed);
    }
    let generation = active_generation(&target.connection).unwrap();
    let archived = crate::persistent_store::archive::is_archived(&target.connection, &generation, "char").unwrap();
    let rows = target.connection.prepare("SELECT key,status FROM lww_receive_rows WHERE status<>'done' ORDER BY key").unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let units = target.connection.prepare("SELECT key,value,version FROM lww_units WHERE key LIKE '[\"archive\"%'").unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap().collect::<Result<Vec<(String, String, String)>, _>>().unwrap();
    println!("native={native} same_page={same_page} archived={archived} waiting={rows:?} archive_units={units:?}");
    // An archived character is not readable.
    let name = target.read_character("char", None).ok().flatten().map(|record| record.value["name"].clone());
    (archived, name, rows)
}

#[test]
fn review_released_apply_converges_on_a_character_restored_before_it_arrived() {
    let (archived, name, rows) = restored_before_its_character(false, false);
    assert!(!archived);
    assert_eq!(name, Some(serde_json::json!("sender-name")));
    assert!(rows.is_empty());
}

#[test]
fn review_kernel_converges_on_a_character_restored_before_it_arrived() {
    let (archived, name, rows) = restored_before_its_character(true, false);
    assert!(!archived);
    assert_eq!(name, Some(serde_json::json!("sender-name")));
    assert!(rows.is_empty());
}

#[test]
fn review_kernel_converges_when_the_restore_and_the_character_share_a_page() {
    let (archived, name, rows) = restored_before_its_character(true, true);
    assert!(!archived);
    assert_eq!(name, Some(serde_json::json!("sender-name")));
    assert!(rows.is_empty());
}
