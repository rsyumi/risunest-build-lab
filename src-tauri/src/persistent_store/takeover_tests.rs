use super::super::{tests::open_fixture, ConversationMutation, WorkingSetCommit};
use super::*;
use serde_json::{json, Value};

fn request(reads: Value, document: &str) -> TakeoverRequest {
    serde_json::from_value(json!({ "lease": format!("snapshot-{}", uuid::Uuid::new_v4()), "document": document, "reads": reads })).unwrap()
}

fn window(id: &str, occurrence: &str) -> Value {
    json!({ "read": "conversationWindow", "query": { "characterId": "char-a", "conversationId": "conv-long",
        "anchorMessageId": id, "anchorOccurrence": occurrence, "before": 0, "after": 0 } })
}

fn metadata(conversation: &str) -> Value {
    json!({ "read": "conversationMetadata", "characterId": "char-a", "conversationId": conversation })
}

/// The read of an answer without its value, and the value, which is null for a read that found nothing.
fn split(read: &HeldRead) -> (Value, Option<Value>) {
    let mut read = json!(read);
    let value = read.as_object_mut().unwrap().remove("value");
    (read, value)
}

fn append(store: &mut PersistentStore, message: Value) -> i64 {
    let expected_revision = store.revision().unwrap();
    store.commit(&WorkingSetCommit { expected_revision, conversations: Some(vec![ConversationMutation::ReplaceRange {
        character_id: "char-a".into(), conversation_id: "conv-long".into(), start: 130, delete_count: 0, messages: vec![message],
        conversation: None, patch: None, configured_index: None,
    }]), ..Default::default() }).unwrap().revision
}

#[test]
fn a_takeover_answers_what_its_lease_reads() {
    let (_directory, mut store, _) = open_fixture();
    let shown = store.revision().unwrap();
    let committed = append(&mut store, json!({ "role": "user", "data": "Question", "chatId": "question" }));
    let asked = json!([{ "read": "workingSetChanges", "afterRevision": shown, "afterKey": null, "limit": 512 },
        metadata("conv-long"), metadata("deleted"), window("question", "first"), window("unknown", "last")]);
    // The page's own reads of these units are checked against the same file.
    let contract: Value = serde_json::from_str(include_str!("../../../src/ts/storage/tests/fixtures/takeoverReads.json")).unwrap();
    let mut units: Vec<String> = serde_json::from_value(contract["units"].clone()).unwrap();
    // No selection holds the account.
    units.push(r#"["root","account"]"#.into());
    let request = request(asked.clone(), "page");
    let taken = store.hold_takeover(&request, committed, &units, MAX_HELD_BYTES).unwrap();
    assert_eq!((taken.lease.as_str(), taken.revision, taken.library_identity.as_str()),
        (request.lease.as_str(), committed, store.library_identity().unwrap().as_str()));

    let lease = Some(request.lease.as_str());
    let detail = store.read_character("char-a", lease).unwrap().unwrap().value;
    let question = store.read_conversation_window(&serde_json::from_value(window("question", "first")["query"].clone()).unwrap(), lease).unwrap();
    let mut expected: Vec<_> = asked.as_array().unwrap().iter().cloned().zip([
        json!(store.working_set_change_page(&request.lease, shown, None, 512).unwrap()),
        json!(store.read_conversation_metadata("char-a", "conv-long", lease).unwrap()), Value::Null, json!(question), Value::Null,
    ]).collect();
    expected.extend(contract["reads"].as_array().unwrap().iter().cloned().zip([
        json!({ "revision": committed, "fields": { "username": store.read_root(lease).unwrap().value["username"] }, "orders": {}, "members": {} }),
        json!({ "revision": committed, "value": { "lastInteraction": detail["lastInteraction"] } }),
    ]));
    assert!(expected[0].1.as_array().unwrap().contains(&json!({ "kind": "conversation", "key1": "char-a", "key2": "conv-long" })));
    assert_eq!(taken.reads.iter().map(split).collect::<Vec<_>>(),
        expected.into_iter().map(|(query, value)| (query, Some(value))).collect::<Vec<_>>());
    assert_eq!(question.unwrap().value.messages[0]["data"], "Question");
}

#[test]
fn a_long_chat_and_a_large_card_send_no_more_than_the_limit() {
    let (_directory, mut store, _) = open_fixture();
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![super::super::lww::UnitMutation::Set {
        key: risunest_sync_wire::unit::UnitKey::new(&["character", "char-a", "desc"]).unwrap(), value: json!("d".repeat(64 * 1024)),
    }]), ..Default::default() }).unwrap();
    let committed = append(&mut store, json!({ "role": "char", "data": "r".repeat(8 * 1024), "chatId": "long" }));
    let request = request(json!([window("long", "last"), window("msg-129", "last"), metadata("conv-long")]), "page");
    let units = [r#"["character","char-a","lastInteraction"]"#, r#"["character","char-a","desc"]"#].map(String::from);
    let limit = 4096;

    let taken = store.hold_takeover(&request, committed, &units[..1], limit).unwrap();
    // The large row is named as left out, and the lease still reads it.
    let (long, value) = split(&taken.reads[0]);
    let mut left_out = window("long", "last");
    left_out["leftOut"] = json!(true);
    assert_eq!((long, value), (left_out, None));
    let read = store.read_conversation_window(&serde_json::from_value(window("long", "last")["query"].clone()).unwrap(), Some(&request.lease)).unwrap();
    assert_eq!(read.unwrap().value.messages[0]["chatId"], "long");
    // What follows it is there, and of the card only the field that changed.
    let held: Vec<_> = taken.reads[1..].iter().map(|read| split(read).1.expect("a small read was left out")).collect();
    assert_eq!(held[0]["value"]["messages"][0]["chatId"], "msg-129");
    assert_eq!(held[1]["value"]["totalMessages"], 131);
    assert_eq!(held[2]["value"].as_object().unwrap().keys().collect::<Vec<_>>(), ["lastInteraction"]);
    assert!(json!(taken).to_string().len() < 2 * limit);

    let whole = store.hold_takeover(&self::request(json!([]), "page"), committed, &units, limit).unwrap();
    let (card, value) = split(whole.reads.last().unwrap());
    assert_eq!((&card["leftOut"], value), (&json!(true), None));
}

#[test]
fn a_takeover_leaves_no_lease_that_its_page_does_not_know() {
    let (_directory, mut store, _) = open_fixture();
    let revision = store.revision().unwrap();
    let first = request(json!([metadata("conv-long")]), "page");
    store.hold_takeover(&first, revision, &[], MAX_HELD_BYTES).unwrap();
    // The name stays with the revision that the page reads through it.
    let committed = append(&mut store, json!({ "role": "user", "data": "Question", "chatId": "question" }));
    store.hold_takeover(&first, committed, &[], MAX_HELD_BYTES).unwrap_err();
    assert_eq!(store.read_conversation_metadata("char-a", "conv-long", Some(&first.lease)).unwrap().unwrap().value.total_messages, 130);

    // The page can give a request up before the command comes to it.
    let given_up = request(json!([]), "page");
    store.release_revision(&given_up.lease).unwrap();
    store.hold_takeover(&given_up, committed, &[], MAX_HELD_BYTES).unwrap_err();

    let early = request(json!([]), "page");
    assert!(matches!(store.hold_takeover(&early, committed + 1, &[], MAX_HELD_BYTES), Err(StoreError::RevisionConflict { .. })));
    for name in ["", "page", "snapshot-", "snapshot-1", &format!("snapshot-{committed}-{}", uuid::Uuid::new_v4())] {
        store.hold_takeover(&TakeoverRequest { lease: name.into(), ..early.clone() }, committed, &[], MAX_HELD_BYTES).unwrap_err();
    }
    assert_eq!(store.revision_leases.len(), 1);
    store.release_revision_leases_of(&|document| document == "page").unwrap();
    assert_eq!((store.revision_leases.len(), store.active_readers.active_count()), (0, 0));
}
