//! What a send reads and keeps open once its scripts have waited.
use super::{finish, gated, loopback, phase, plugin_editoutput::{answer, next_call, show_dialog}, reply, serve, service, CancelReason, Harness, OwnerExecution, Phase,
    ReadyPreparation, Ticket};
use crate::{
    native_generation::{host_port::{HostExchange, HostPort}, inputs::PreparationError},
    persistent_store::{CheckpointMode, ConversationMutation, PersistentStore, WorkingSetCommit},
};
use risunest_sync_wire::stamp::DecimalU64;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

type Preparing = tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>>;

fn chat(count: usize) -> Vec<Value> {
    (0..count).map(|index| json!({ "role": if index % 2 == 0 { "user" } else { "char" }, "data": format!("Row {index}."),
        "chatId": format!("row-{index}"), "extra": index })).collect()
}

fn trigger(kind: &str, effect: Value) -> Value { json!({ "comment": "", "type": kind, "conditions": [], "effect": [effect] }) }

fn lua(script: &str) -> Value { trigger("manual", json!({ "type": "triggerlua", "code": script })) }

fn scripted(server: &loopback::Server, triggers: Vec<Value>, paged: bool) -> Harness {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut harness = super::output_harness(&server.origin, &json!({ "messages": chat(40), "character": { "triggerscript": triggers,
        "lowLevelAccess": true } }));
    if paged { harness.page_history(); } else { harness.hold_history(); }
    harness
}

fn prepare(harness: &Harness, ticket: Ticket, port: &Arc<HostPort>) -> Preparing {
    tokio::spawn(service::prepare_ready_ollama_async(ticket, harness.host.clone(), harness.access.clone(), Arc::default(), None, Some(port.clone())))
}

/// Sends the request of a prepared send, whose provider answers only after no reader is open.
async fn send(harness: &Harness, task: Preparing, port: &Arc<HostPort>, server: &loopback::Server, release: &Notify, case: &str)
    -> tokio::task::JoinHandle<OwnerExecution> {
    let mut ready = match super::prepared(task).await { Ok(ReadyPreparation::Ready(ready)) => ready, prepared => panic!("{case}: {prepared:?}") };
    ready.attach_host_port(|| Some(port.clone()));
    let execution = harness.execute(ready);
    server.seen().await;
    assert_eq!(harness.store.active_revision_readers(), 0, "{case}");
    release.notify_one();
    execution
}

/// The next question of a script, which the page shows.
async fn asked(port: &HostPort, consumer: uuid::Uuid, delivered: &mut Option<HostExchange>) -> DecimalU64 {
    let (id, _) = next_call(port, consumer, delivered).await;
    show_dialog(port, consumer, id).await;
    id
}

fn replace(harness: &mut Harness, start: i64, delete_count: i64, messages: Vec<Value>) {
    harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(),
        conversation_id: "conversation".into(), start, delete_count, messages, conversation: None, configured_index: None, patch: None }]),
        ..Default::default() });
}

/// A chat that is gone after a wait gives the script nothing new, and the send ends as one whose chat changed. Messages of
/// another writer that cannot be read end it with an error, which the script cannot catch.
#[tokio::test]
async fn a_wait_fails_the_send_only_over_new_messages_that_cannot_be_read() {
    let script = r#"onStart = async(function(id)
        pcall(function() alertInput(id, "?"):await() end)
        setChatVar(id, "after", getChatData(id, 0))
    end)"#;
    for (paged, gone) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("paged {paged}, gone {gone}");
        let server = serve(Vec::new()).await;
        let mut harness = scripted(&server, vec![lua(script)], paged);
        let ticket = harness.reserve();
        let port = Arc::<HostPort>::default();
        let task = prepare(&harness, ticket, &port);
        let (consumer, mut delivered) = (uuid::Uuid::new_v4(), None);
        let id = asked(&port, consumer, &mut delivered).await;
        if gone {
            harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::Delete { character_id: "character".into(),
                conversation_id: "conversation".into() }]), ..Default::default() });
        } else {
            replace(&mut harness, 0, 1, vec![json!({ "role": "user", "data": "Theirs.", "chatId": "row-0" })]);
            let database = harness.store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE);
            let changed = rusqlite::Connection::open(database).unwrap()
                .execute("UPDATE messages SET value = '{' WHERE conversation_id = 'conversation' AND message_index = 39", []).unwrap();
            assert_eq!(changed, 1, "{case}");
        }
        answer(&port, consumer, id, r#"{"ok":true,"value":"yes"}"#).await;
        match super::prepared(task).await {
            Ok(ReadyPreparation::Existing(status)) if gone => assert_eq!(status.phase, Phase::Stale, "{case}"),
            Ok(ReadyPreparation::Failed { error: PreparationError::Invalid(name), status }) if !gone =>
                assert_eq!((name.as_str(), status.phase), ("history-wait", Phase::Failed), "{case}"),
            prepared => panic!("{case}: {prepared:?}"),
        }
        assert!(server.requests().is_empty(), "{case}");
        assert_eq!(harness.store.active_revision_readers(), 0, "{case}");
        if !gone { assert_eq!(harness.store.read_conversation_metadata("character", "conversation", None).unwrap().unwrap().value.conversation["scriptstate"].get("$after"), None); }
    }
}

/// While a script of a send waits for an answer, the send has one reader open in a chat it reads in pages and none in a
/// complete one, however often it waits. No checkpoint, commit, replacement of the library or reopening of the store waits
/// for it, and none is left once the request runs or the send has ended. A Stop leaves the question open and lets the script
/// run on to its end, as in the page.
#[tokio::test]
async fn a_waiting_send_has_one_reader_open_at_most_and_nothing_waits_for_it() {
    for handler in ["onStart", "onOutput"] { for paged in [false, true] { for end in ["sent", "stopped", "closed", "replaced"] {
        let case = &format!("{handler}, paged {paged}, {end}");
        let script = format!(r#"{handler} = async(function(id)
            setChat(id, 1, "Script.")
            for index = 1, 3 do
                alertInput(id, "?"):await()
                setChatVar(id, "seen", getChatData(id, 0) .. getChatData(id, 1))
            end
        end)"#);
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""A reply.""#, None))]).await;
        let mut harness = scripted(&server, vec![lua(&script)], paged);
        let (ticket, port) = (harness.reserve(), Arc::<HostPort>::default());
        let (mut preparing, mut sending) = (Some(prepare(&harness, ticket.clone(), &port)), None);
        if handler == "onOutput" { sending = Some(send(&harness, preparing.take().unwrap(), &port, &server, &release, case).await); }
        let (consumer, mut delivered) = (uuid::Uuid::new_v4(), None);
        for wait in 1..=3 {
            let id = asked(&port, consumer, &mut delivered).await;
            assert_eq!(harness.store.active_revision_readers(), usize::from(paged), "{case}, wait {wait}");
            harness.store.checkpoint_or_passive(CheckpointMode::Truncate).unwrap();
            match end {
                "stopped" if wait == 3 => { service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::User).unwrap(); }
                "closed" if wait == 3 => {
                    service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Lifecycle).unwrap();
                    continue;
                }
                "replaced" if wait == 3 => {
                    let stage = harness.store.replace_begin().unwrap();
                    harness.store.replace_put_root(&stage.staging_id, &json!({ "syntheticReplacement": true })).unwrap();
                    harness.store.replace_put_presets(&stage.staging_id, &[]).unwrap();
                    harness.store.replace_commit(&stage.staging_id, Some(harness.store.revision().unwrap())).unwrap();
                }
                _ => replace(&mut harness, 0, 1, vec![json!({ "role": "user", "data": format!("Theirs {wait}."), "chatId": "row-0" })]),
            }
            delivered = answer(&port, consumer, id, r#"{"ok":true,"value":"yes"}"#).await;
        }
        if let Some(task) = preparing {
            if end == "sent" { sending = Some(send(&harness, task, &port, &server, &release, case).await); }
            else {
                let prepared = super::prepared(task).await;
                assert!(!matches!(prepared, Ok(ReadyPreparation::Ready(_))), "{case}: {prepared:?}");
            }
        }
        if let Some(task) = sending {
            let execution = finish(task).await;
            if end == "sent" { assert_eq!(phase(&execution), Phase::Completed, "{case}: {execution:?}"); }
        }
        assert_eq!(harness.store.active_revision_readers(), 0, "{case}");
        if end == "sent" { assert_eq!(harness.conversation()["scriptstate"]["$seen"], "Theirs 3.Script.", "{case}"); }
        if end == "closed" { drop(PersistentStore::open(harness.directory.path()).unwrap()); }
    } } }
}

/// A send that began with the newest messages only because the chat was large sends what a complete one does once a wait has
/// read a short chat.
#[tokio::test]
async fn a_wait_reads_the_messages_before_an_automatic_window_again() {
    let script = r#"onStart = async(function(id)
        getChatData(id, 0)
        alertInput(id, "?"):await()
    end)"#;
    let mut sends = Vec::new();
    for limited in [false, true] {
        let case = &format!("limited {limited}");
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""A reply.""#, None))]).await;
        let mut harness = scripted(&server, vec![lua(script)], false);
        let ticket = if limited { harness.store.generation_reserve_ollama_limited(&harness.intent, None, 1024).unwrap().0 } else { harness.reserve() };
        let port = Arc::<HostPort>::default();
        let preparing = prepare(&harness, ticket, &port);
        let (consumer, mut delivered) = (uuid::Uuid::new_v4(), None);
        let id = asked(&port, consumer, &mut delivered).await;
        assert_eq!(harness.store.active_revision_readers(), usize::from(limited), "{case}");
        replace(&mut harness, 0, 38, Vec::new());
        answer(&port, consumer, id, r#"{"ok":true,"value":"yes"}"#).await;
        finish(send(&harness, preparing, &port, &server, &release, case).await).await;
        sends.push(serde_json::from_slice::<Value>(&server.requests()[0].body).unwrap()["messages"].clone());
    }
    assert!(sends[0].as_array().unwrap().iter().any(|row| row["content"] == "Synthetic greeting."), "{}", sends[0]);
    assert_eq!(sends[0], sends[1]);
}

/// What another writer changes at its `step` in a chat of `count` messages.
fn theirs(step: usize, count: usize) -> (i64, i64, Vec<Value>) {
    let row = |id: String| json!({ "role": "user", "data": format!("Theirs {step}."), "chatId": id, "extra": step });
    match step % 4 {
        0 => (0, 1, vec![row("row-0".into())]),
        1 => (count as i64, 0, vec![row(format!("last-{step}"))]),
        2 => (0, 0, vec![row(format!("front-{step}")), row(format!("second-{step}"))]),
        _ => (5, 1, Vec::new()),
    }
}

/// A send that holds only the last message asks and stores what one that holds them all does, whatever another writer
/// changes at each wait of its triggers, scripts and listeners. The triggers of a helper request read the messages that
/// the script began with.
#[tokio::test]
async fn waits_in_every_stage_give_the_same_send_over_pages() {
    let script = r#"
        listenEdit("editRequest", function(id, messages)
            alertInput(id, "?"):await()
            alertInput(id, "?"):await()
            messages[#messages].content = messages[#messages].content .. getChatData(id, 0) .. math.floor(getChatLength(id))
            return messages
        end)
        listenEdit("editOutput", function(id, text)
            alertInput(id, "?"):await()
            setChatVar(id, "heard", getChatData(id, 0) .. math.floor(getChatLength(id)))
            alertInput(id, "?"):await()
            return text .. getChatData(id, 1)
        end)
        onStart = async(function(id)
            local seen = {}
            setChat(id, 1, "Start.")
            for index = 1, 4 do
                alertInput(id, "?"):await()
                seen[index] = table.concat({math.floor(getChatLength(id)), getChatData(id, 0), getChatData(id, 2), getChatData(id, -1)}, "|")
                if index == 1 then addChat(id, "user", "Added over " .. getFullChat(id)[1].data) end
                if index % 2 == 0 then seen[index] = seen[index] .. LLM(id, {{role = "user", content = seen[index]}}).result end
                setChat(id, 6, "Start " .. index .. ".")
            end
            setChatVar(id, "start", table.concat(seen, "\n"))
        end)
        onOutput = async(function(id)
            local seen = {}
            setChat(id, 7, "Output.")
            for index = 1, 4 do
                alertInput(id, "?"):await()
                seen[index] = table.concat({math.floor(getChatLength(id)), getChatData(id, 0), getChatData(id, 7), getChatData(id, -1)}, "|")
                if index == 2 then addChat(id, "char", "Added over " .. getFullChat(id)[1].data) end
                if index == 3 then removeChat(id, 3) end
            end
            setChatVar(id, "output", table.concat(seen, "\n"))
        end)
    "#;
    let before = trigger("start", json!({ "type": "v2ModifyChat", "index": "0", "indexType": "value", "value": "Trigger.", "valueType": "value", "indent": 0 }));
    let rule = trigger("request", json!({ "type": "v2SetRequestState", "index": "0", "indexType": "value", "value": "{{previouschatlog::0}}|{{previouschatlog::9}}",
        "valueType": "value", "indent": 0 }));
    for ruled in [false, true] {
        let mut sends = Vec::new();
        for paged in [false, true] {
            let case = &format!("ruled {ruled}, paged {paged}");
            let release = Arc::new(Notify::new());
            let server = serve(vec![reply(r#""Helper 1.""#, None), reply(r#""Helper 2.""#, None), reply(r#""A reply.""#, None)]).await;
            let mut triggers = vec![before.clone(), lua(script)];
            if ruled { triggers.push(rule.clone()); }
            let mut harness = scripted(&server, triggers, paged);
            let (ticket, port) = (harness.reserve(), Arc::<HostPort>::default());
            let (mut preparing, mut sending) = (Some(prepare(&harness, ticket, &port)), None);
            let (consumer, mut delivered) = (uuid::Uuid::new_v4(), None);
            for step in 0..12 {
                if step == 6 { sending = Some(send(&harness, preparing.take().unwrap(), &port, &server, &release, case).await); }
                let id = asked(&port, consumer, &mut delivered).await;
                assert!(harness.store.active_revision_readers() <= usize::from(paged), "{case}, step {step}");
                let (start, delete_count, messages) = theirs(step, harness.messages().len());
                replace(&mut harness, start, delete_count, messages);
                delivered = answer(&port, consumer, id, r#"{"ok":true,"value":"yes"}"#).await;
            }
            let execution = finish(sending.unwrap()).await;
            assert_eq!(phase(&execution), Phase::Completed, "{case}: {execution:?}");
            let requests: Vec<Value> = server.requests().iter().map(|request| serde_json::from_slice::<Value>(&request.body).unwrap()["messages"].clone()).collect();
            let rows: Vec<Value> = harness.messages().into_iter()
                .map(|row| if row.get("extra").is_some() { row } else { json!({ "role": row["role"], "data": row["data"] }) }).collect();
            sends.push((requests, rows, harness.conversation()["scriptstate"].clone()));
        }
        assert_eq!(sends[0], sends[1], "ruled {ruled}");
        let (requests, _, variables) = &sends[1];
        for (request, content) in requests.iter().zip(["42|Trigger.|Row 2.|Added over Trigger.", "43|Theirs 2.|Trigger.|Added over Trigger."]) {
            assert_eq!(request[0]["content"], if ruled { "Row 0.|Row 9." } else { content });
        }
        assert_eq!(requests[2].as_array().unwrap().last().unwrap()["content"], "Synthetic author note.Theirs 2.43");
        assert_eq!(variables["$heard"], "Theirs 4.44");
        assert_eq!(variables["$output"], "46|Theirs 8.|Start 4.|A reply.Theirs 2.\n47|Theirs 8.|Start 4.|Theirs 9.\n\
            50|Theirs 10.|Row 2.|Added over Theirs 8.\n49|Theirs 10.|Start 3.|Added over Theirs 8.");
    }
}
