//! Edits of stored messages that a reply commits.

use super::*;
use crate::native_generation::inputs::SendMode;
use crate::persistent_store::generation::test_rows::{add_unread, take_unread};
use risunest_sync_wire::unit::UnitValue;

fn recorded(id: &str) -> (Value, Value) {
    let read = |text: &str| {
        let file: Value = serde_json::from_str(text).unwrap();
        file["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap_or_else(|| panic!("no case {id}")).clone()
    };
    (read(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.cases.json")),
        read(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.expected.json"))["result"].clone())
}

// The replies of a case as the provider sends them.
fn tape(case: &Value) -> Vec<Reply> {
    case["replies"].as_array().unwrap().iter().map(|answer| {
        if let Some(chunks) = answer["stream"].as_array() {
            return Reply::Stream(chunks.iter().enumerate().map(|(index, text)|
                (stream_line(&json!({"message":{"content":text},"done":index + 1 == chunks.len()})), None)).collect());
        }
        if let Some(choices) = answer["multiline"].as_array() {
            let choices: Vec<_> = choices.iter().enumerate().map(|(index, text)|
                json!({"index":index,"message":{"role":"assistant","content":text},"finish_reason":"stop"})).collect();
            return Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() };
        }
        reply(&answer["content"].to_string(), None)
    }).collect()
}

fn case_harness(origin: &str, case: &Value) -> Harness {
    let answers = |kind: &str| case["replies"].as_array().unwrap().iter().any(|answer| answer.get(kind).is_some());
    let (choices, streaming) = (answers("multiline"), answers("stream"));
    let mut root = json!({"useStreaming":streaming});
    let mut preset = json!({"useStreaming":streaming});
    if choices {
        root["genTime"] = json!(2);
        root["openAIKey"] = json!("synthetic-key");
        preset["aiModel"] = json!("gpt-5.4");
    }
    let mut character = json!({});
    let mut triggers = Vec::new();
    if let Some(code) = case["lua"].as_str() {
        triggers.push(json!({"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}));
    }
    if case["effects"].is_array() {
        triggers.push(json!({"comment":"","type":"output","conditions":[],"effect":case["effects"]}));
    }
    if case["pressed"].is_array() {
        triggers.push(json!({"comment":"Synthetic button","type":"manual","conditions":[],"effect":case["pressed"]}));
    }
    if !triggers.is_empty() { character["triggerscript"] = json!(triggers); }
    for (target, field) in [(&mut root, "root"), (&mut preset, "preset"), (&mut character, "character")] {
        if let Some(patch) = case[field].as_object() { target.as_object_mut().unwrap().extend(patch.clone()); }
    }
    let mut messages = case["messages"].clone();
    add_unread(&mut messages);
    let mut harness = output_harness(origin, &json!({"second":case["second"],"root":root,"preset":preset,"character":character,
        "conversation":case["conversation"],"messages":messages}));
    if case["continue"] == true { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
    harness
}

async fn ready(harness: &mut Harness, server: &loopback::Server) -> ReadyOllama {
    let mut ready = harness.ready().await;
    if harness.store.read_root(None).unwrap().value["genTime"] == 2 {
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    }
    ready
}

// The stored conversation after a restart, in the form the TypeScript recording keeps.
fn stored(harness: &Harness, case: &Value) -> Value {
    let reopened = PersistentStore::open(harness.directory.path()).unwrap();
    let mut chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    take_unread(&mut chat["message"], &case["messages"]);
    let known: Vec<_> = case["messages"].as_array().unwrap().iter().map(|row| row["chatId"].clone()).collect();
    let messages: Vec<_> = chat["message"].as_array().unwrap().iter().map(|row| {
        if row.get("generationInfo").is_some() {
            let mut seen = json!({"reply":true,"role":row["role"],"data":row["data"]});
            if let Some(candidates) = row["responseVariants"]["candidates"].as_array() {
                seen["variants"] = candidates.iter().map(|candidate| candidate["messages"].as_array().unwrap().iter()
                    .map(|row| json!({"role":row["role"],"data":row["data"]})).collect::<Vec<_>>()).collect();
            }
            return seen;
        }
        let mut row = row.clone();
        if !known.contains(&row["chatId"]) {
            assert!(row["chatId"].as_str().is_some_and(|id| !id.is_empty()), "{row}");
            row["chatId"] = json!("new");
        }
        row
    }).collect();
    json!({"messages":messages,"note":chat.get("note"),"scriptstate":chat.get("scriptstate").cloned().unwrap_or(json!({}))})
}

fn recorded_state(expected: &Value) -> Value {
    json!({"messages":expected["messages"],"note":expected["note"],"scriptstate":expected["scriptstate"]})
}

fn wire(server: &loopback::Server) -> Vec<Value> {
    server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect()
}

fn resends(harness: &Harness, ticket: &Ticket) -> bool {
    let terminal = harness.store.generation_execution(ticket).unwrap().unwrap().terminal;
    matches!(terminal, Some(generation::TerminalDecision::Normal { resend_chat: true, .. }))
}

// Runs a recorded send with the sends that follow it, and compares what it stored and asked with the recording.
async fn replay(id: &str) -> (Harness, Ticket, OwnerExecution) {
    let (case, expected) = recorded(id);
    replay_case(id, &case, &expected, None).await
}

async fn replay_case(id: &str, case: &Value, expected: &Value, window: Option<usize>) -> (Harness, Ticket, OwnerExecution) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut replies = tape(case);
    let mut pressed = case["pressed"].is_array().then(|| Arc::new(Notify::new()));
    if let Some(release) = &pressed {
        let first = replies.remove(0);
        replies.insert(0, gated(release, first));
    }
    let server = serve(replies).await;
    let mut harness = case_harness(&server.origin, case);
    harness.intent.history_window = window.map(|_| crate::native_generation::inputs::HistoryWindowRequest { multiplier: 1.0 });
    let mut next = ready(&mut harness, &server).await;
    let journal: Value = serde_json::from_str(&harness.store.device_store().unwrap().connection().query_row(
        "SELECT value FROM device_settings WHERE key='native-generation-journal-v1'", [], |row| row.get::<_, String>(0)).unwrap()).unwrap();
    let record = &journal["journal"]["records"][next.ticket().sequence.0.to_string()];
    assert_eq!(record["preparation"]["window"]["start"].as_u64(), window.map(|start| start as u64), "{id}");
    let (ticket, execution) = loop {
        let ticket = next.ticket().clone();
        let task = harness.execute(next);
        if let Some(release) = pressed.take() {
            use crate::native_generation::interaction::{tests::press, InteractionReply};
            server.seen().await;
            let reply = press(&mut harness.store, "Synthetic button").await;
            assert!(matches!(&reply, InteractionReply::Committed { end: Some(end), .. } if end.ran && end.failed.is_none()), "{id}: {reply:?}");
            release.notify_one();
        }
        let execution = finish(task).await;
        let follow_up = execution.result.as_ref().ok().and_then(|status| status.follow_up.clone());
        if let Some(crate::native_generation::operation::FollowUp::Continue { used_continue_tokens, .. }) = follow_up {
            harness.intent.mode = SendMode::Continue { used_continue_tokens };
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            let (child, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, Some(&ticket)).unwrap();
            next = harness.ready_for(&child, RegistryLimits::PRODUCTION).await;
        } else if resends(&harness, &ticket) {
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            next = ready(&mut harness, &server).await;
        } else {
            break (ticket, execution);
        }
    };
    assert_eq!(stored(&harness, case), recorded_state(expected), "{id}: {:?}", execution.diagnostic);
    let requests = wire(&server);
    assert_eq!(requests.len(), expected["requests"], "{id}");
    let prompt = requests.last().unwrap()["messages"].as_array().unwrap();
    let last: Vec<_> = prompt[prompt.len().saturating_sub(3)..].iter()
        .map(|message| json!({"role":message["role"],"content":message["content"]})).collect();
    assert_eq!(json!(last), expected["lastPrompt"], "{id}");
    let outcome = match &expected["returned"] {
        Value::Bool(true) => Phase::Completed,
        Value::Bool(false) => Phase::Stale,
        _ => Phase::Failed,
    };
    assert_eq!(phase(&execution), outcome, "{id}: {:?}", execution.diagnostic);
    (harness, ticket, execution)
}

#[tokio::test]
async fn a_button_pressed_while_the_answer_is_awaited_writes_beside_the_send() {
    for id in ["pressed-append", "pressed-continue-append", "pressed-edit-cut"] { replay(id).await; }
}

#[tokio::test]
async fn an_output_trigger_stores_its_note_with_the_reply() {
    for id in ["note", "note-twice", "note-linked", "note-then-error"] { replay(id).await; }
}

// The queued writes of the note and its preset link, as another device receives them.
fn queued_note(store: &PersistentStore) -> Vec<lww::Change> {
    store.library_rows().prepare("SELECT key,stamp,value FROM lww_outbox WHERE key LIKE '[\"conversation\",%'
        AND (key LIKE '%\"note\"]' OR key LIKE '%\"authorNotePreset\"]') ORDER BY key").unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))).unwrap()
        .map(|row| {
            let (key, stamp, value) = row.unwrap();
            lww::Change { key: serde_json::from_value(json!(key)).unwrap(), stamp: serde_json::from_str(&stamp).unwrap(),
                value: serde_json::from_str(&value).unwrap() }
        }).collect()
}

#[tokio::test]
async fn a_note_after_a_reply_detaches_the_chat_from_its_note_preset() {
    let written = "A note from the reply.";
    // The second note repeats the text its link was made for, so only the link changes.
    for note in ["", written] {
        let (mut case, _) = recorded("note");
        case["root"] = json!({"authorNotePresets":[{"id":"preset-note","name":"Synthetic","text":"Preset note."}]});
        case["conversation"] = json!({"note":note,"authorNotePreset":{"id":"preset-note",
            "fingerprint":crate::persistent_store::author_note::fingerprint(note)}});
        let server = serve(tape(&case)).await;
        let mut harness = case_harness(&server.origin, &case);
        let mut device = case_harness(&server.origin, &case);
        let other = &mut device.store;
        for store in [&mut harness.store, &mut *other] { bind(store, SyncTarget::Server("synthetic-server".into())); }
        let ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        let chat = harness.conversation();
        assert_eq!((&chat["note"], chat.get("authorNotePreset")), (&json!(written), None), "{note}");
        assert_eq!(chat["scriptstate"]["$read"], written);
        assert_output_row(&harness, &ticket, &execution, "Synthetic reply.");
        let linked: i64 = harness.store.library_rows().query_row("SELECT (SELECT count(*) FROM conversations WHERE compact_detail LIKE '%authorNotePreset%'
            OR external_fields LIKE '%authorNotePreset%') + (SELECT count(*) FROM record_fields WHERE field='authorNotePreset')", [], |row| row.get(0)).unwrap();
        assert_eq!(linked, 0, "{note}");

        let changes = queued_note(&harness.store);
        let removed: Vec<_> = changes.iter().filter(|change| change.value == UnitValue::Deleted).map(|change| change.key.components()[3].clone()).collect();
        assert_eq!(removed, ["authorNotePreset"], "{note}");
        assert!(other.read_conversation("character", "conversation", None).unwrap().unwrap().value.get("authorNotePreset").is_some());
        let header = lww::Header { binding_authority: other.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() };
        other.lww_stage_receive(&lww::StageReceive { header: header.clone(), changes,
            progress: lww::Progress { kind: "server".into(), cursor: 1.into(), writer_id: None }, admitted_time_upper_ms: u64::MAX.into() }).unwrap();
        other.lww_apply_receive(&lww::ApplyReceive { header: header.clone(), generating: Vec::new() }).unwrap();
        other.lww_finish_receive(&header).unwrap();
        let received = other.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!((&received["note"], received.get("authorNotePreset")), (&json!(written), None), "{note}");
    }
}

#[tokio::test]
async fn an_output_trigger_moves_messages_around_the_stored_reply() {
    for id in ["cut-before", "cut-before-relative", "append-user", "append-char", "append-then-cut", "modify-around-cut", "v1-cut-impersonate",
        "append-then-error", "choices-append-cut", "stream-append-cut"] {
        replay(id).await;
    }
}

// The later effects of the trigger read what the command left. In TypeScript they still read the messages from before it.
#[tokio::test]
async fn a_command_of_an_output_trigger_moves_messages_around_the_stored_reply() {
    for (id, read) in [
        ("command-send", json!({"$after":"5","$seen":"Added by a command."})),
        ("command-send-as", json!({"$seen":"Asked by a command."})),
        ("command-comment", json!({"$seen":"Synthetic reply.<Comment>\nA remark.\n</Comment>"})),
        ("command-cut-before", json!({"$rows":"1","$seen":"First question."})),
        ("command-cut-reply", json!({})),
        ("command-del", json!({"$rows":"2"})),
        ("command-stream-send", json!({"$after":"5"})),
    ] {
        let (case, mut expected) = recorded(id);
        expected["scriptstate"].as_object_mut().unwrap().extend(read.as_object().unwrap().clone());
        replay_case(id, &case, &expected, None).await;
    }
}

#[tokio::test]
async fn an_output_script_moves_messages_around_the_stored_reply() {
    for id in ["lua-role", "lua-add-remove", "lua-insert-before", "lua-insert-tail", "lua-cut", "lua-reorder", "lua-full-chat-edit",
        "lua-append-then-error", "lua-then-effects"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_trigger_moves_messages_around_a_continued_reply() {
    for id in ["continue-cut-before", "continue-append", "lua-continue-insert", "stream-continue-cut", "stream-continue-append"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_trigger_can_remove_the_reply_it_follows() {
    for id in ["cut-reply", "cut-everything", "append-twice-cut-reply", "continue-cut-reply", "stream-cut-reply",
        "lua-remove-reply", "lua-full-chat-drops-reply"] {
        let (mut harness, ticket, _) = replay(id).await;
        let saved = harness.conversation();
        restart_owner(&harness.store, &ticket);
        assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, Phase::Stale, "{id}");
        assert_eq!(harness.conversation(), saved, "{id}");
    }
}

#[tokio::test]
async fn the_requests_after_a_reply_read_the_messages_its_output_trigger_left() {
    for id in ["append-resend", "igp-after-append", "auto-continue-after-append", "auto-continue-after-cut"] { replay(id).await; }
}

#[tokio::test]
async fn an_output_listener_moves_messages_before_the_reply_is_added() {
    for id in ["listen-text", "listen-role", "listen-add", "listen-insert-before", "listen-remove", "listen-remove-tail", "listen-cut",
        "listen-cut-everything", "listen-full-chat", "listen-add-then-error", "listen-add-then-effects", "listen-add-then-script"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_listener_moves_messages_around_a_reply_that_has_its_row() {
    for id in ["listen-choices-add", "listen-choices-second-cut", "listen-continue-insert", "listen-continue-add",
        "listen-stream-add", "listen-stream-cut", "listen-stream-continue-insert"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_listener_can_remove_the_reply_it_follows() {
    for id in ["listen-choices-second-removes-reply", "listen-continue-remove-tail", "listen-stream-remove-reply"] {
        let (mut harness, ticket, _) = replay(id).await;
        let saved = harness.conversation();
        restart_owner(&harness.store, &ticket);
        assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, Phase::Stale, "{id}");
        assert_eq!(harness.conversation(), saved, "{id}");
    }
}

// The next send to each of the two conversations.
async fn send_again(harness: &mut Harness, label: &str) {
    harness.faults(Vec::new());
    harness.intent.mode = SendMode::default();
    for conversation in ["conversation", "other"] {
        harness.intent.target.conversation_id = conversation.into();
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_or_else(|error| panic!("{label}, {conversation}: {error:?}"));
        let prepared = harness.prepare(&ticket).await;
        assert!(matches!(prepared, Ok(ReadyPreparation::Ready(_))), "{label}, {conversation}: {prepared:?}");
    }
}

// The rows of a send without another writer, once that writer changed the text of the first message.
fn edited(rows: &Value) -> Value {
    let mut rows = rows.clone();
    for row in rows.as_array_mut().unwrap() { if row["chatId"] == "message-a" { row["data"] = json!("Edited elsewhere."); } }
    rows
}

fn edited_elsewhere() -> Vec<Option<Fault>> {
    vec![Some(Fault::Before(Box::new(|store| {
        let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        // The script can have cut it already.
        if chat["message"][0]["chatId"] == "message-a" { edit_first_message(store, "Edited elsewhere."); }
    })))]
}

const REMOVED: [&str; 7] = ["cut-reply", "cut-everything", "continue-cut-reply", "stream-cut-reply", "lua-remove-reply",
    "lua-full-chat-drops-reply", "listen-choices-second-removes-reply"];

// Another writer's edit at any point of the send leaves its end as it is without that writer, and no later send waits for it.
#[tokio::test]
async fn a_reply_that_is_gone_ends_the_send_the_same_beside_another_writer() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut cases: Vec<_> = REMOVED.iter().map(|id| (*id, recorded(id).0)).collect();
    let mut silent = recorded("append-user").0;
    silent["replies"] = json!([{"multiline":[]}]);
    cases.push(("no-answer", silent));
    for (id, mut case) in cases {
        case["second"] = json!(true);
        let sent = Moved { case, replied: Value::Null, moved: Value::Null };
        let (alone, ticket, execution) = sent.run(|_, _| Vec::new()).await;
        let (rows, output) = (sent.rows(&alone), alone.evidence(&ticket).output);
        let end = (phase(&execution), format!("{:?}", execution.diagnostic));
        assert_eq!(end.0 == Phase::Stale, id != "no-answer", "{id}: {end:?}");
        for segment in 0.. {
            let label = format!("{id}, edited before segment {segment}");
            let (mut harness, ticket, execution) = sent.run(|_, _|
                at(segment, edited_elsewhere())).await;
            if harness.access.faults.lock().unwrap().front().is_some() { assert!(segment > 2, "{label}"); break; }
            assert_eq!((phase(&execution), format!("{:?}", execution.diagnostic)), end, "{label}");
            // The edit can also come after the last write of the send.
            let expected = edited(&rows);
            assert_eq!(sent.rows(&harness), expected, "{label}");
            let evidence = harness.evidence(&ticket);
            assert_eq!((std::mem::discriminant(&evidence.output), evidence.status.pending_commit), (std::mem::discriminant(&output), false), "{label}");
            assert!(harness.store.generation_active().unwrap().is_empty(), "{label}");
            send_again(&mut harness, &label).await;
            assert_eq!(sent.rows(&harness), expected, "{label}");
        }
    }
}

// A button's message comes before the reply that the output trigger then cuts.
#[tokio::test]
async fn a_cut_reply_after_a_pressed_button_ends_the_send() {
    for (label, change) in [
        ("trigger", json!({"effects":[{"type":"v2CutChat","start":"0","startType":"value","end":"4","endType":"value","indent":0}]})),
        ("script", json!({"effects":null,"lua":"onOutput = async(function(id)\nremoveChat(id, -1)\nend)"})),
        ("streamed", json!({"effects":[{"type":"v2CutChat","start":"0","startType":"value","end":"4","endType":"value","indent":0}],
            "replies":[{"stream":["Synthetic ","reply."]}]})),
    ] {
        let (mut case, mut expected) = recorded("pressed-append");
        case.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        case["second"] = json!(true);
        expected["messages"].as_array_mut().unwrap().pop();
        expected["returned"] = json!(false);
        for name in ["$rows", "$seen"] { expected["scriptstate"].as_object_mut().unwrap().remove(name); }
        let (mut harness, _, _) = replay_case(label, &case, &expected, None).await;
        assert!(harness.store.generation_active().unwrap().is_empty(), "{label}");
        send_again(&mut harness, label).await;
    }
}

// The process ends after a commit of the send, and before it reads the receipt.
#[tokio::test]
async fn a_send_beside_another_writer_settles_after_a_restart_when_its_reply_is_gone() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for id in ["cut-reply", "continue-cut-reply", "lua-remove-reply", "stream-cut-reply"] {
        let (mut case, expected) = recorded(id);
        case["second"] = json!(true);
        let sent = Moved { moved: edited(&expected["messages"]), replied: Value::Null, case };
        let mut removed = 0;
        for lost in 2..12 {
            let label = format!("{id}, segment {lost} lost");
            let server = serve(tape(&sent.case)).await;
            let mut harness = case_harness(&server.origin, &sent.case);
            let ready = ready(&mut harness, &server).await;
            let ticket = ready.ticket().clone();
            let mut faults = at(1, edited_elsewhere());
            faults.extend(at(lost - 2, vec![Some(Fault::LoseReply)]));
            faults.extend(ends());
            harness.faults(faults);
            let _ = finish(harness.execute(ready)).await;
            // A segment without a commit loses nothing.
            if harness.access.store.is_poisoned() { continue; }
            if harness.access.faults.lock().unwrap().len() > ends().len() { break; }
            restart_owner(&harness.store, &ticket);
            let recovered = harness.store.generation_recover(&ticket).unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert!(recovered.phase.terminal() && !recovered.pending_commit, "{label}: {recovered:?}");
            assert_eq!(harness.store.generation_recover(&ticket).unwrap(), recovered, "{label}");
            let rows = sent.rows(&harness);
            if recovered.checkpoint.0 != 0 && rows == sent.moved {
                assert_eq!(recovered.phase, Phase::Stale, "{label}");
                removed += 1;
            }
            assert_eq!(rows[0]["data"], "Edited elsewhere.", "{label}");
            send_again(&mut harness, &label).await;
        }
        assert!(removed > 0, "{id}");
    }
}

// The scripts of a send that reads only the newest messages count the older ones, and never change them.
#[tokio::test]
async fn edits_after_a_reply_keep_the_messages_before_the_history_window() {
    for (id, shifted) in [
        ("append-user", &[][..]),
        ("append-then-cut", &[(r#""start":"2""#, r#""start":"4""#), (r#""end":"5""#, r#""end":"7""#)]),
        ("stream-append-cut", &[(r#""start":"1""#, r#""start":"3""#), (r#""end":"5""#, r#""end":"7""#)]),
        ("continue-cut-before", &[(r#""start":"2""#, r#""start":"4""#), (r#""end":"4""#, r#""end":"6""#)]),
        ("lua-insert-before", &[("insertChat(id, 1,", "insertChat(id, 3,"), ("setChat(id, 0,", "setChat(id, 2,")]),
        ("lua-reorder", &[]),
        ("lua-full-chat-edit", &[]),
        ("listen-add", &[]),
        ("listen-cut", &[("cutChat(id, 1, 3)", "cutChat(id, 3, 5)")]),
        ("listen-choices-second-cut", &[("cutChat(id, 1, 9)", "cutChat(id, 3, 11)")]),
        ("listen-continue-insert", &[("insertChat(id, 0,", "insertChat(id, 2,")]),
        ("listen-stream-cut", &[("cutChat(id, 1, 9)", "cutChat(id, 3, 11)")]),
    ] {
        let (case, mut expected) = recorded(id);
        let mut source = case.to_string();
        for (from, to) in shifted {
            assert!(source.contains(from), "{id}: {from}");
            source = source.replace(from, to);
        }
        let mut case: Value = serde_json::from_str(&source).unwrap();
        let older = [json!({"role":"user","data":"Older question.","chatId":"older-a"}), json!({"role":"char","data":"Older answer.","chatId":"older-b"})];
        for messages in [&mut case["messages"], &mut expected["messages"]] {
            let messages = messages.as_array_mut().unwrap();
            for row in messages.iter_mut().filter(|row| row["chatId"] == "message-a") { row["disabled"] = json!("allBefore"); }
            messages.splice(..0, older.clone());
        }
        replay_case(id, &case, &expected, Some(older.len())).await;
    }
}

// The messages an earlier choice moved are stored while the listener of a later one waits for a dialog.
#[tokio::test]
async fn a_waiting_output_listener_keeps_the_messages_an_earlier_choice_moved() {
    use crate::native_generation::host_port::HostPort;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (mut case, expected) = recorded("listen-choices-add");
    case["lua"] = json!(case["lua"].as_str().unwrap().replace("return value ..",
        "if value == 'Second choice.' then alertInput(id, value):await() end\nreturn value .."));
    let mut waiting = expected["messages"].as_array().unwrap()[..5].to_vec();
    // The choice the listener has not finished is kept as the provider sent it.
    waiting[4]["variants"] = json!([[{"role":"char","data":"First choice. Heard."}], [{"role":"char","data":"Second choice."}]]);
    for answered in [true, false] {
        let server = serve(tape(&case)).await;
        let mut harness = case_harness(&server.origin, &case);
        harness.intent.host.as_mut().unwrap().page_calls = true;
        let mut ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let id = plugin_editoutput::open_choice_dialog(&port, consumer, "Second choice.").await;
        assert_eq!(stored(&harness, &case)["messages"], json!(waiting));
        if !answered { harness.faults(ends()); }
        assert!(plugin_editoutput::answer(&port, consumer, id, r#"{"ok":true,"value":""}"#).await.is_none());
        let execution = finish(task).await;
        if answered {
            assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
            assert_eq!(stored(&harness, &case)["messages"], expected["messages"]);
        } else {
            restart_owner(&harness.store, &ticket);
            let recovered = harness.store.generation_recover(&ticket).unwrap();
            assert_eq!(harness.store.generation_recover(&ticket).unwrap(), recovered);
            assert_eq!(stored(&harness, &case)["messages"], json!(waiting));
        }
        assert_eq!(server.requests().len(), 1);
    }
}

// The stored forms of a send whose output trigger or listener moves messages after the reply is stored.
struct Moved { case: Value, replied: Value, moved: Value }

impl Moved {
    fn new(id: &str) -> Self {
        let (case, expected) = recorded(id);
        let mut replied = case["messages"].as_array().unwrap().clone();
        replied.push(expected["messages"].as_array().unwrap().iter().find(|row| row["reply"] == true).unwrap().clone());
        Self { replied: json!(replied), moved: expected["messages"].clone(), case }
    }

    async fn run(&self, faults: impl FnOnce(&Harness, &Ticket) -> Vec<Option<Fault>>) -> (Harness, Ticket, OwnerExecution) {
        let server = serve(tape(&self.case)).await;
        let mut harness = case_harness(&server.origin, &self.case);
        let ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        harness.faults(faults(&harness, &ticket));
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(server.requests().len(), 1);
        (harness, ticket, execution)
    }

    fn rows(&self, harness: &Harness) -> Value { stored(harness, &self.case)["messages"].clone() }

    // The store segments that write the reply and then the edits of its trigger.
    async fn writes(&self) -> (usize, usize) {
        let (mut reply, mut edits) = (None, None);
        for ended in 2..16 {
            let (mut harness, ticket, _) = self.run(|_, _| at(ended, ends())).await;
            restart_owner(&harness.store, &ticket);
            for _ in 0..2 {
                harness.store.generation_recover(&ticket).unwrap();
                let rows = self.rows(&harness);
                if rows == self.moved { edits.get_or_insert(ended - 1); }
                else if rows == self.replied { reply.get_or_insert(ended - 1); }
                else { assert_eq!((rows, reply), (self.case["messages"].clone(), None), "{ended}"); }
            }
            if edits.is_some() { break; }
        }
        (reply.expect("the reply was never stored alone"), edits.expect("the edits were never stored"))
    }
}

fn at(segment: usize, faults: Vec<Option<Fault>>) -> Vec<Option<Fault>> {
    (0..segment).map(|_| None).chain(faults).collect()
}

// Nothing of the process reaches the store any more.
fn ends() -> Vec<Option<Fault>> { (0..32).map(|_| Some(Fault::Unavailable)).collect() }

#[tokio::test]
async fn a_reply_outlives_a_process_that_ends_before_the_edits_after_it() {
    // A trigger that cuts the first two messages and adds one after the reply, and a listener that adds one before it.
    for id in ["append-then-cut", "listen-add"] {
        let sent = Moved::new(id);
        let (reply, edits) = sent.writes().await;
        assert!(reply < edits, "{id}");
        for (segment, rows) in [(reply, &sent.replied), (edits, &sent.moved)] {
            // The write lands, but the process ends before it reads the receipt.
            let (mut harness, ticket, _) = sent.run(|_, _| at(segment, std::iter::once(Some(Fault::LoseReply)).chain(ends()).collect())).await;
            let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
            restart_owner(&reopened, &ticket);
            let recovered = reopened.generation_recover(&ticket).unwrap();
            assert_eq!((&sent.rows(&harness), recovered.pending_commit), (rows, false), "{id}");
            let revision = reopened.revision().unwrap();
            assert_eq!(reopened.generation_recover(&ticket).unwrap(), recovered);
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap(), recovered);
            assert_eq!(harness.store.revision().unwrap(), revision, "{id}: nothing is written twice");
        }
    }
}

#[tokio::test]
async fn the_edits_of_an_output_trigger_follow_a_change_before_them() {
    let sent = Moved::new("append-then-cut");
    let (_, edits) = sent.writes().await;
    for race in [true, false] {
        let (harness, ticket, execution) = sent.run(|harness, _| {
            let mut other = harness.store.open_native_job_store().unwrap();
            at(edits, vec![Some(if race { Fault::Race(Box::new(move || edit_first_message(&mut other, "Edited in the race."))) }
                else { Fault::Before(Box::new(|store| edit_first_message(store, "Edited in the race."))) })])
        }).await;
        // The trigger cuts the message that changed.
        assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Completed, sent.moved.clone()), "{:?}", execution.diagnostic);
        assert!(matches!(harness.evidence(&ticket).output, OutputState::Committed(_)));
    }
    // A write outside the conversation leaves the positions valid.
    let (harness, _, execution) = sent.run(|harness, _| {
        let mut other = harness.store.open_native_job_store().unwrap();
        at(edits, vec![Some(Fault::Race(Box::new(move || {
            other.commit(&WorkingSetCommit { expected_revision: other.revision().unwrap(),
                root_mutations: Some(vec![RootMutation::Set { key: "language".into(), value: json!("ko") }]), ..Default::default() }).unwrap();
        })))])
    }).await;
    assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Completed, sent.moved.clone()), "{:?}", execution.diagnostic);
    // Stop drops the edits, as it drops the variables of the same run, and keeps the reply.
    let (harness, ticket, execution) = sent.run(|_, ticket| {
        let ticket = ticket.clone();
        at(edits, vec![Some(Fault::Before(Box::new(move |store| { service::cancel_generation(store, &ticket).unwrap(); })))])
    }).await;
    assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Cancelled, sent.replied.clone()), "{:?}", execution.diagnostic);
    assert!(matches!(harness.evidence(&ticket).output, OutputState::Committed(_)));
}

// `setFullChat` gives a message without an ID one. Beside another writer it cannot be found again.
#[tokio::test]
async fn a_replaced_list_stores_a_message_without_an_id_once_beside_another_writer() {
    let (mut case, _) = recorded("lua-full-chat-edit");
    case["messages"][1] = json!({"role":"char","data":"First answer.","chatId":"","disabled":true});
    case["lua"] = json!("onOutput = async(function(id)\nlocal chat = getFullChat(id) chat[1].data = 'Edited.' table.insert(chat, 2, { role = 'user', data = 'New row.' }) setFullChat(id, chat)\nend)");
    let mut replied = case["messages"].as_array().unwrap().clone();
    replied.push(json!({"reply":true,"role":"char","data":"Synthetic reply."}));
    let mut moved = replied.clone();
    moved[0]["data"] = json!("Edited.");
    moved[1] = json!({"role":"char","data":"First answer.","chatId":"new"});
    moved.insert(1, json!({"role":"user","data":"New row.","chatId":"new"}));
    let sent = Moved { case, replied: json!(replied), moved: json!(moved) };
    let (_, edits) = sent.writes().await;
    let mut other = sent.case["messages"][2].clone();
    other["data"] = json!("Edited elsewhere.");
    moved[2] = sent.case["messages"][1].clone();
    moved[3] = other;
    let (harness, _, execution) = sent.run(|_, _| at(edits, vec![Some(Fault::Before(Box::new(|store| {
        let mut other = store.read_conversation("character", "conversation", None).unwrap().unwrap().value["message"][2].clone();
        other["data"] = json!("Edited elsewhere.");
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: "character".into(), conversation_id: "conversation".into(), start: 2, delete_count: 1, messages: vec![other],
            conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
    })))])).await;
    assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Completed, json!(moved)), "{:?}", execution.diagnostic);
}

#[tokio::test]
async fn a_rerolled_reply_keeps_its_variants_when_its_output_trigger_moves_messages() {
    let original = json!({"role":"char","data":"Original.","chatId":"original"});
    let (mut case, _) = recorded("append-then-cut");
    case["messages"][2]["chatId"] = json!("anchor");
    case["conversation"] = json!({"rerollRecovery":{"attemptId":"synthetic-reroll","phase":"generating","startIndex":3,"anchorId":"anchor",
        "original":[original],"responseCount":1,"outputs":{}}});
    let server = serve(tape(&case)).await;
    let mut harness = case_harness(&server.origin, &case);
    let ticket = harness.reserve();
    harness.store.generation_bind_reroll(&ticket, "live").unwrap();
    let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let chat = harness.conversation();
    let rows = chat["message"].as_array().unwrap().clone();
    assert_eq!(rows.iter().map(|row| &row["data"]).collect::<Vec<_>>(), ["Second question.", "Synthetic reply.", "Appended question."]);
    let id = rows[1]["chatId"].as_str().unwrap();
    assert_eq!((&chat["rerollRecovery"]["startIndex"], &chat["rerollRecovery"]["outputs"][id]), (&json!(1), &rows[1]));
    let finished = harness.store.generation_finish_reroll(&ticket, generation::RerollAction::Commit, "live").unwrap();
    assert!(matches!(finished, generation::RerollDisposition::Projected(_)), "{finished:?}");
    let finished = harness.messages();
    assert_eq!(finished.len(), 3);
    assert_eq!((&finished[0], &finished[2]), (&rows[0], &rows[2]));
    let candidates = finished[1]["responseVariants"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.iter().map(|candidate| &candidate["messages"][0]["data"]).collect::<Vec<_>>(), ["Original.", "Synthetic reply."]);
}

// What a person meets after a reply that the output trigger removed from a changed conversation.
struct Seen { label: String, rows: Vec<String>, ended: String, pending: bool, recovered: String, reconciled: String, same_chat: String, other_chat: String, pressed: String }

impl Seen {
    fn ended_well(&self) -> bool { !self.pending && self.reconciled.starts_with("Ok") && self.other_chat.starts_with("Ok") }
}

async fn probe_once(label: &str, case: &Value, press_first: bool, faults: Vec<Option<Fault>>) -> Seen {
    use crate::native_generation::interaction::tests::press;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut case = case.clone();
    case["second"] = json!(true);
    let mut replies = tape(&case);
    let release = press_first.then(|| Arc::new(Notify::new()));
    if let Some(release) = &release {
        let first = replies.remove(0);
        replies.insert(0, gated(release, first));
    }
    replies.push(reply(r#""Later reply.""#, None));
    let server = serve(replies).await;
    let mut harness = case_harness(&server.origin, &case);
    let ready = ready(&mut harness, &server).await;
    let ticket = ready.ticket().clone();
    harness.faults(faults);
    let mut task = harness.execute(ready);
    if let Some(release) = &release {
        server.seen().await;
        let pressed = press(&mut harness.store, "Synthetic button").await;
        eprintln!("PROBE {label}: press {pressed:?}");
        release.notify_one();
    }
    let ended = match tokio::time::timeout(std::time::Duration::from_secs(20), &mut task).await {
        Ok(execution) => { let execution = execution.unwrap(); format!("{:?} diagnostic {:?}", execution.result, execution.diagnostic) }
        Err(_) => { task.abort(); "NEVER ENDED".into() }
    };
    let texts = |harness: &Harness| harness.messages().iter().map(|row| row["data"].as_str().unwrap_or("?").to_owned()).collect::<Vec<_>>();
    let rows = texts(&harness);
    let record: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
    let record = record["journal"]["records"][ticket.sequence.0.to_string()].clone();
    eprintln!("PROBE {label}: phase {} attempt {} joined {} place {}", record["phase"], record["attempt"], record["joined"], record["reply_place"]);
    harness.faults(Vec::new());
    restart_owner(&harness.store, &ticket);
    let mut store = PersistentStore::open(harness.directory.path()).unwrap();
    store.generation_reset_undecodable_journal().unwrap();
    store.generation_drop_unresolvable_attempts().unwrap();
    let recovered = format!("{:?}", store.generation_recover(&ticket));
    let reconciled = format!("{:?}", store.generation_reconcile_orphans());
    let pending = !serde_json::from_str::<Value>(&journal(&store)).unwrap()["journal"]["records"][ticket.sequence.0.to_string()]["attempt"].is_null();
    let pressed = if case["pressed"].is_array() { format!("{:?}", press(&mut harness.store, "Synthetic button").await) } else { "none".into() };
    harness.intent.target.expected_revision = harness.store.revision().unwrap();
    let mut starts = Vec::new();
    for chat in ["conversation", "other"] {
        harness.intent.target.conversation_id = chat.into();
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        starts.push(match service::reserve_ollama(&mut harness.store, &harness.intent) {
            Err(error) => format!("Err(reserve {error:?})"),
            Ok(ticket) => match harness.prepare(&ticket).await {
                Ok(ReadyPreparation::Ready(_)) => "Ok(ready)".into(),
                Ok(other) => format!("Err(not ready {other:?})"),
                Err(error) => format!("Err(prepare {error:?})"),
            },
        });
    }
    let other_chat = starts.pop().unwrap();
    let seen = Seen { label: label.into(), rows, ended, pending, recovered, reconciled, same_chat: starts.pop().unwrap(), other_chat, pressed };
    eprintln!("PROBE {label}: rows {:?}\n  ended {}\n  after restart: pending {} recover {}\n  reconcile {}\n  same chat {}\n  other chat {}\n  button {}",
        seen.rows, seen.ended, seen.pending, seen.recovered, seen.reconciled, seen.same_chat, seen.other_chat, seen.pressed);
    seen
}

#[tokio::test]
async fn probe_a_removed_reply_after_a_press() {
    let (mut cut, _) = recorded("pressed-append");
    cut["effects"] = json!([{"type":"v2CutChat","start":"0","startType":"value","end":"4","endType":"value","indent":0}]);
    let mut script = cut.clone();
    script["effects"] = Value::Null;
    script["lua"] = json!("onOutput = async(function(id)\nremoveChat(id, -1)\nend)");
    let mut streamed = cut.clone();
    streamed["replies"] = json!([{"stream":["Synthetic ","reply."]}]);
    let mut seen = Vec::new();
    for (label, case) in [("cut", &cut), ("script", &script), ("streamed", &streamed)] { seen.push(probe_once(label, case, true, Vec::new()).await); }
    let failed: Vec<_> = seen.iter().filter(|seen| !seen.ended_well()).map(|seen| &seen.label).collect();
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test]
async fn probe_a_removed_reply_beside_an_edit() {
    let mut failed = Vec::new();
    for id in ["cut-reply", "continue-cut-reply", "lua-remove-reply"] {
        let (case, _) = recorded(id);
        for segment in 0..9 {
            let label = format!("{id} edit before segment {segment}");
            let seen = probe_once(&label, &case, false, at(segment, vec![Some(Fault::Before(Box::new(|store| edit_first_message(store, "Edited meanwhile."))))])).await;
            if !seen.ended_well() { failed.push(label); }
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test]
async fn probe_a_provider_that_offers_no_answer_beside_an_edit() {
    let (mut case, _) = recorded("append-user");
    case["replies"] = json!([{"multiline":[]}]);
    let mut failed = Vec::new();
    for segment in 0..9 {
        let label = format!("no answer, edit before segment {segment}");
        let seen = probe_once(&label, &case, false, at(segment, vec![Some(Fault::Before(Box::new(|store| edit_first_message(store, "Edited meanwhile."))))])).await;
        if !seen.ended_well() { failed.push(label); }
    }
    assert!(failed.is_empty(), "{failed:?}");
}

// Another writer's change to the messages, whatever the send has stored by then.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Foreign { Append, AppendBare, Front, RemoveFirst, RemoveLast, RemoveTwo, RemoveAll, EditFirst, EditLast, EditUser, Swap, Variable, DeleteChat }
const FOREIGN: [Foreign; 13] = [Foreign::Append, Foreign::AppendBare, Foreign::Front, Foreign::RemoveFirst, Foreign::RemoveLast, Foreign::RemoveTwo,
    Foreign::RemoveAll, Foreign::EditFirst, Foreign::EditLast, Foreign::EditUser, Foreign::Swap, Foreign::Variable, Foreign::DeleteChat];

fn foreign_write(store: &mut PersistentStore, change: Foreign) {
    let Some(chat) = store.read_conversation("character", "conversation", None).unwrap() else { return };
    let old = chat.value["message"].as_array().unwrap().clone();
    let mut rows = old.clone();
    let bare = json!({"role":"user","data":"F-ROW"});
    let mut row = bare.clone();
    row["chatId"] = json!(uuid::Uuid::new_v4().to_string());
    match change {
        Foreign::Append => rows.push(row),
        Foreign::AppendBare => rows.push(bare),
        Foreign::Front => rows.insert(0, row),
        Foreign::RemoveFirst => { if !rows.is_empty() { rows.remove(0); } }
        Foreign::RemoveLast => { rows.pop(); }
        Foreign::RemoveTwo => { rows.pop(); rows.pop(); }
        Foreign::RemoveAll => rows.clear(),
        Foreign::EditFirst => if let Some(row) = rows.first_mut() { row["data"] = json!("F-EDIT"); },
        Foreign::EditLast => if let Some(row) = rows.last_mut() { row["data"] = json!("F-EDIT"); },
        Foreign::EditUser => if let Some(row) = rows.iter_mut().rfind(|row| row["role"] == "user") { row["data"] = json!("F-EDIT"); },
        Foreign::Swap => if rows.len() > 1 { rows.swap(0, 1); },
        Foreign::Variable => {
            let mut state = chat.value["scriptstate"].clone();
            state["$foreign"] = json!("yes");
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: state }]), ..Default::default() }).unwrap();
            return;
        }
        Foreign::DeleteChat => {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::Delete {
                character_id: "character".into(), conversation_id: "conversation".into() }]), ..Default::default() }).unwrap();
            return;
        }
    }
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::ReplaceRange {
        character_id: "character".into(), conversation_id: "conversation".into(), start: 0, delete_count: old.len() as i64, messages: rows,
        conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
}

fn rows_seen(store: &PersistentStore) -> String {
    let Some(chat) = store.read_conversation("character", "conversation", None).unwrap() else { return "(no chat)".into() };
    let rows: Vec<_> = chat.value["message"].as_array().unwrap().iter().map(|row| {
        let text: String = row["data"].as_str().unwrap_or("?").chars().take(26).collect();
        let variants = row["responseVariants"]["candidates"].as_array().map(|rows| format!("^{}", rows.len())).unwrap_or_default();
        format!("{}{}{variants}", if row.get("generationInfo").is_some() { "*" } else { "" }, text)
    }).collect();
    let state = &chat.value["scriptstate"];
    format!("[{}]{}{}", rows.join(" | "), if state["$foreign"] == "yes" { " +fv" } else { "" }, if state["$t"] == "1" { " +tv" } else { "" })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum When { Before, Race, CrashThenWrite, LostThenWrite, Stop, AfterEnd }

// One send with one foreign write. Returns how many store segments it used, and what is left.
async fn mix(case: &Value, change: Foreign, when: When, segment: usize) -> (usize, String) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut replies = tape(case);
    replies.extend((0..3).map(|_| reply(r#""Later reply.""#, None)));
    let server = serve(replies).await;
    let mut harness = case_harness(&server.origin, case);
    let ticket = harness.reserve();
    if case["reroll"] == true { harness.store.generation_bind_reroll(&ticket, "live").unwrap(); }
    let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    if harness.store.read_root(None).unwrap().value["genTime"] == 2 { ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin)); }
    let fault = match when {
        When::Before => Some(Fault::Before(Box::new(move |store| foreign_write(store, change)))),
        When::Race => { let mut other = harness.store.open_native_job_store().unwrap(); Some(Fault::Race(Box::new(move || foreign_write(&mut other, change)))) }
        When::CrashThenWrite => Some(Fault::Unavailable),
        When::LostThenWrite => Some(Fault::LoseReply),
        When::Stop => { let ticket = ticket.clone(); Some(Fault::Before(Box::new(move |store| {
            foreign_write(store, change);
            if let Err(error) = service::cancel_generation(store, &ticket) { println!("MIX STOP REFUSED {error:?}"); }
        }))) }
        When::AfterEnd => None,
    };
    let crash = matches!(when, When::CrashThenWrite | When::LostThenWrite);
    let mut faults = at(segment, vec![fault]);
    if crash { faults.extend(ends()); }
    let total = 60;
    while faults.len() < total { faults.push(None); }
    harness.faults(faults);
    let mut task = harness.execute(ready);
    let mut notes = Vec::new();
    let ended = match tokio::time::timeout(std::time::Duration::from_secs(20), &mut task).await {
        Ok(Ok(execution)) => match &execution.result {
            Ok(status) => format!("{:?}", status.phase),
            Err(error) => format!("ERR {error:?} / {:?}", execution.diagnostic),
        },
        Ok(Err(_)) if when == When::LostThenWrite => return (0, "skip".into()),
        Ok(Err(error)) => format!("PANIC {error}"),
        Err(_) => { task.abort(); "NEVER ENDED".into() }
    };
    let used = total - harness.access.faults.lock().unwrap_or_else(|error| error.into_inner()).len();
    if crash {
        foreign_write(&mut harness.store, change);
        restart_owner(&harness.store, &ticket);
        let mut store = PersistentStore::open(harness.directory.path()).unwrap();
        store.generation_drop_unresolvable_attempts().unwrap();
        match store.generation_recover(&ticket) { Ok(status) => notes.push(format!("recovered {:?}", status.phase)), Err(error) => notes.push(format!("RECOVER {error:?}")) }
    } else { notes.push(ended.clone()); }
    if when == When::AfterEnd { foreign_write(&mut harness.store, change); }
    if ended == "Completed" && case["reroll"] == true {
        notes.push(match harness.store.generation_finish_reroll(&ticket, generation::RerollAction::Commit, "live") {
            Ok(end) => format!("{end:?}").split(|at: char| !at.is_alphanumeric()).next().unwrap().to_owned(), Err(error) => format!("REROLL {error:?}") });
    }
    let record: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
    let record = &record["journal"]["records"][ticket.sequence.0.to_string()];
    if !record["attempt"].is_null() { notes.push("OPEN ATTEMPT".into()); }
    if record["phase"] == "Running" { notes.push("STILL RUNNING".into()); }
    let rows = rows_seen(&harness.store);
    if !crash {
        restart_owner(&harness.store, &ticket);
        if let Err(error) = harness.store.generation_reconcile_orphans() { notes.push(format!("RECONCILE {error:?}")); }
        let after = rows_seen(&harness.store);
        if after != rows { notes.push(format!("LATER {after}")); }
    }
    notes.push(rows);
    (used, notes.join(" ; "))
}

async fn mixes(cases: &[(&str, Value)]) {
    for (name, case) in cases {
        for when in [When::Before, When::Race, When::CrashThenWrite, When::LostThenWrite, When::Stop, When::AfterEnd] {
            if when == When::AfterEnd && case["reroll"] != true { continue; }
            for change in FOREIGN {
                if when != When::Before && matches!(change, Foreign::Swap | Foreign::RemoveTwo | Foreign::EditUser | Foreign::AppendBare) { continue; }
                let mut outcomes: Vec<(String, Vec<usize>)> = Vec::new();
                for segment in 0..24 {
                    let (used, outcome) = mix(case, change, when, segment).await;
                    if used != 0 && segment >= used { break; }
                    if when == When::AfterEnd && segment > 0 { break; }
                    match outcomes.iter_mut().find(|(known, _)| *known == outcome) {
                        Some((_, at)) => at.push(segment), None => outcomes.push((outcome, vec![segment])),
                    }
                }
                for (outcome, at) in outcomes { println!("MIX {name}\t{when:?}\t{change:?}\t{at:?}\t{outcome}"); }
            }
        }
    }
}

fn named(id: &str) -> (&str, Value) { (id, recorded(id).0) }

fn plain(name: &'static str, id: &str) -> (&'static str, Value) {
    let (mut case, _) = recorded(id);
    case["effects"] = json!([{"type":"v2SetVar","var":"t","operator":"=","value":"1","valueType":"value","indent":0}]);
    (name, case)
}

fn rerolled(name: &'static str, id: &str) -> (&'static str, Value) {
    let (mut case, _) = recorded(id);
    case["messages"][2]["chatId"] = json!("anchor");
    case["conversation"] = json!({"rerollRecovery":{"attemptId":"synthetic-reroll","phase":"generating","startIndex":3,"anchorId":"anchor",
        "original":[{"role":"char","data":"Original.","chatId":"original"}],"responseCount":1,"outputs":{}}});
    case["reroll"] = json!(true);
    (name, case)
}

#[tokio::test]
async fn mix_plain() { mixes(&[plain("plain", "append-user"), plain("continue", "continue-append")]).await; }
#[tokio::test]
async fn mix_streamed() { mixes(&[plain("stream", "stream-append-cut"), plain("stream-continue", "stream-continue-append")]).await; }
#[tokio::test]
async fn mix_choices() { mixes(&[plain("choices", "choices-append-cut"), named("listen-choices-add")]).await; }
#[tokio::test]
async fn mix_reroll() { mixes(&[rerolled("reroll", "note"), rerolled("reroll-stream", "stream-append-cut")]).await; }
#[tokio::test]
async fn mix_edits() { mixes(&[named("append-then-cut"), named("lua-insert-before"), named("continue-cut-before")]).await; }
#[tokio::test]
async fn mix_listeners() { mixes(&[named("listen-add"), named("listen-cut"), named("listen-stream-add"), named("listen-continue-insert")]).await; }
