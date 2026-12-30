use super::*;

fn conversation_json(store: &PersistentStore, character_id: &str, conversation_id: &str) -> (String, String) {
    let parsed = store
        .read_conversation(character_id, conversation_id, None)
        .expect("read parsed conversation");
    let stored = store
        .read_stored_conversation(character_id, conversation_id, None)
        .expect("read stored conversation");
    (
        serde_json::to_string(&parsed).expect("serialize parsed conversation"),
        serde_json::to_string(&stored).expect("serialize stored conversation"),
    )
}

fn window_json(store: &PersistentStore, query: &ConversationWindowQuery) -> (String, String) {
    let parsed = store
        .read_conversation_window(query, None)
        .expect("read parsed window");
    let stored = store
        .read_stored_conversation_window(query, None)
        .expect("read stored window");
    (
        serde_json::to_string(&parsed).expect("serialize parsed window"),
        serde_json::to_string(&stored).expect("serialize stored window"),
    )
}

fn window_query(conversation_id: &str) -> ConversationWindowQuery {
    ConversationWindowQuery {
        character_id: "char-a".to_owned(),
        conversation_id: conversation_id.to_owned(),
        start_index: None,
        limit: None,
        anchor_message_id: None,
        anchor_occurrence: None,
        before: None,
        after: None,
        skip_parser_work: None,
    }
}

#[test]
fn stored_conversation_reads_send_the_same_json_as_parsed_reads() {
    let (_directory, store, _) = open_fixture();
    // A stored message with text and numbers that a reformatting writer would change.
    let message = json!({"role": "char", "data": "é \u{1F600} \"quoted\"\n", "chatId": "msg-001", "time": 1.5e-7, "z": {"b": 1, "a": [0.1, -2]}});
    store
        .connection
        .execute(
            "UPDATE messages SET value = ?1 WHERE character_id = 'char-a' AND conversation_id = 'conv-long' AND message_index = 1",
            params![serde_json::to_string(&message).unwrap()],
        )
        .expect("store synthetic message");

    for (character_id, conversation_id) in [("char-a", "conv-long"), ("char-a", "conv-short"), ("char-b", "conv-beta"), ("char-a", "absent")] {
        let (parsed, stored) = conversation_json(&store, character_id, conversation_id);
        assert_eq!(stored, parsed, "{character_id}/{conversation_id}");
    }

    let mut queries = vec![window_query("conv-long"), window_query("conv-short"), window_query("absent")];
    let mut range = window_query("conv-long");
    range.start_index = Some(1);
    range.limit = Some(20);
    queries.push(range);
    let mut anchored = window_query("conv-long");
    anchored.anchor_message_id = Some("msg-050".to_owned());
    anchored.anchor_occurrence = Some(AnchorOccurrence::Last);
    anchored.before = Some(3);
    anchored.after = Some(4);
    queries.push(anchored);
    for query in &queries {
        let (parsed, stored) = window_json(&store, query);
        assert_eq!(stored, parsed, "{query:?}");
    }
}

#[test]
fn stored_conversation_reads_keep_the_detail_shape_without_messages() {
    let (_directory, mut store, _) = open_fixture();
    let owner = crate::persistent_store::query::conversation_owner("char-a", "conv-short");
    // A detail out of key order that still carries a `message` key from an older writer.
    put_record_body(
        &mut store,
        owner,
        r#"{"zeta":1,"id":"conv-short","message":[{"stale":true}],"alpha":{"b":2,"a":1},"name":"Short"}"#,
    );
    store
        .connection
        .execute(
            "UPDATE conversations SET message_count = 0 WHERE character_id = 'char-a' AND conversation_id = 'conv-short'",
            [],
        )
        .expect("store synthetic detail");
    store
        .connection
        .execute("DELETE FROM messages WHERE character_id = 'char-a' AND conversation_id = 'conv-short'", [])
        .expect("empty the conversation");

    let (parsed, stored) = conversation_json(&store, "char-a", "conv-short");
    assert_eq!(stored, parsed);
    assert!(stored.contains(r#"{"zeta":1,"id":"conv-short","message":[],"alpha":{"b":2,"a":1},"name":"Short"}"#), "{stored}");
    let (parsed, stored) = window_json(&store, &window_query("conv-short"));
    assert_eq!(stored, parsed);
    assert!(stored.contains(r#""messages":[]"#), "{stored}");

    // Without a `message` key the messages go last, as `read_conversation` inserts them.
    put_record_body(&mut store, owner, r#"{"zeta":1,"id":"conv-short"}"#);
    let (parsed, stored) = conversation_json(&store, "char-a", "conv-short");
    assert_eq!(stored, parsed);
    assert!(stored.contains(r#"{"zeta":1,"id":"conv-short","message":[]}"#), "{stored}");
}

#[test]
fn generation_spans_follow_same_id_edits_and_keep_the_pinned_revision() {
    let (_directory, mut store, _) = open_fixture();
    let mut job = store.open_native_job_store().unwrap();
    let query = window_query("conv-short");
    let count = store.read_stored_conversation_window(&query, None).unwrap().unwrap().value.total_messages;
    let mut replace = |start, delete_count, messages: Vec<Value>| {
        let mut commit = empty_working_set_commit(job.revision().unwrap());
        commit.conversations = Some(vec![ConversationMutation::ReplaceRange {
            character_id: "char-a".into(), conversation_id: "conv-short".into(), start, delete_count, messages,
            conversation: None, patch: None, configured_index: None,
        }]);
        job.commit(&commit).unwrap();
    };
    replace(0, count, vec![
        json!({"role":"user","data":"Plain","chatId":"a"}),
        json!({"role":"char","data":"Older".repeat(1000),"chatId":"b","disabled":true}),
        json!({"role":"user","data":"Reset","chatId":"c","disabled":"allBefore"}),
        json!({"role":"char","data":"Recent","chatId":"d"}),
    ]);
    let load = |store: &PersistentStore, lease: &str, count| {
        let (db, read) = store.read_view(lease).unwrap();
        store.history_facts.load(db, &read.generation, "char-a", "conv-short", count).unwrap()
    };
    let original = store.pin_revision(None).unwrap().lease;
    let span = load(&store, &original, 4).unwrap().span(0..4).unwrap();
    assert_eq!((span.end, span.enabled, span.last_reset), (4, 1, Some(2)));
    assert!(span.parse_identity && span.plain_body);
    replace(1, 1, vec![json!({"role":"char","data":"{{setvar::seen::1}}","chatId":"b","disabled":true})]);
    let changed = store.pin_revision(None).unwrap().lease;
    // The old page is still cached when the shorter replacement first fits in a whole read.
    let shorter = store.generation_read_rows("char-a", "conv-short", &changed, 0..4, false, 512);
    let facts = load(&store, &changed, 4).unwrap();
    let span = facts.span(0..4).unwrap();
    assert_eq!((shorter.is_ok(), span.parse_identity, facts.id(1)), (true, false, Some("b")));
    assert_eq!(shorter.unwrap()[1]["data"], "{{setvar::seen::1}}");
    assert!(span.plain_body);
    assert!(facts.span(2..4).unwrap().parse_identity);
    assert!(load(&store, &original, 4).unwrap().span(0..4).unwrap().parse_identity);
    replace(4, 0, vec![json!({"role":"user","data":"<Thoughts>New</Thoughts>","chatId":"e"})]);
    let appended = store.pin_revision(None).unwrap().lease;
    let span = load(&store, &appended, 5).unwrap().span(3..5).unwrap();
    assert_eq!(span.enabled, 2);
    assert!(span.parse_identity && !span.plain_body);
    replace(5, 0, vec![
        json!({"role":"char","chatId":"f"}),
        json!({"role":"user","data":7,"chatId":"g"}),
        json!({"role":"char","data":"One\u{0}two","chatId":"h"}),
        json!({"role":"user","data":"Number","chatId":7}),
        json!({"role":7,"data":"Role","chatId":"j"}),
    ]);
    // A send reads the unusual messages themselves and keeps what is known of the others.
    let unusual = store.pin_revision(None).unwrap().lease;
    let facts = load(&store, &unusual, 10).unwrap();
    let known = (4..10).map(|index| {
        let span = facts.span(index..index + 1).unwrap();
        (span.enabled, span.parse_identity, span.plain_body, facts.id(index))
    }).collect::<Vec<_>>();
    assert_eq!(known, [(1, true, false, Some("e")), (1, false, false, Some("f")), (1, false, false, Some("g")), (1, true, true, Some("h")),
        (1, true, false, None), (1, true, false, Some("j"))]);
    assert!(facts.span(2..4).unwrap().plain_body);
    store.connection.execute("DELETE FROM message_page_indexes WHERE character_id='char-a' AND conversation_id='conv-short'", []).unwrap();
    let unindexed = store.pin_revision(None).unwrap().lease;
    assert!(load(&store, &unindexed, 10).is_none());
    assert_eq!(store.generation_read_rows("char-a", "conv-short", &unindexed, 0..10, false, 4096).unwrap()[4]["chatId"], "e");
    for lease in [original, changed, appended, unusual, unindexed] { store.release_revision(&lease).unwrap(); }
}

#[test]
fn an_unleased_window_is_one_revision_when_another_connection_commits_during_the_read() {
    let (_directory, store, _) = open_fixture();
    let query = window_query("conv-short");
    let window = |store: &PersistentStore| {
        let window = store.read_stored_conversation_window(&query, None).unwrap().unwrap();
        (window.revision, window.value.total_messages)
    };
    let range = ConversationWindowQuery { start_index: Some(0), limit: Some(10), ..window_query("conv-short") };
    let metadata = |store: &PersistentStore| {
        let window = store.read_conversation_message_metadata_window(&range, None).unwrap().unwrap();
        (window.revision, window.value.total_messages)
    };
    for read in [&window as &dyn Fn(&PersistentStore) -> (i64, i64), &metadata] {
        let (revision, count) = read(&store);
        let mut job = store.open_native_job_store().unwrap();
        crate::persistent_store::AFTER_READ_TARGET.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            let mut commit = empty_working_set_commit(revision);
            commit.conversations = Some(vec![ConversationMutation::ReplaceRange {
                character_id: "char-a".to_owned(),
                conversation_id: "conv-short".to_owned(),
                start: count,
                delete_count: 0,
                messages: vec![json!({"role": "char", "data": "reply", "chatId": format!("reply-{count}")})],
                conversation: None,
                patch: None,
                configured_index: None,
            }]);
            job.commit(&commit).unwrap();
        })));
        assert_eq!(read(&store), (revision, count));
        assert_eq!(read(&store), (revision + 1, count + 1));
    }
}
