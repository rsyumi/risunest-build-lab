use super::*;
use crate::native_generation::{cbs::PluginCapture, host_port::{HostExchange, HostPort}, inputs::SendMode};
use crate::native_script::lua_thread::RequestListenerNotice;
use risunest_sync_wire::stamp::DecimalU64;
use std::time::Duration;

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-editoutput.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-editoutput.expected.json");

// A send whose reservation sampled `handlers` `editoutput` handlers and `after_request` afterRequest replacers.
pub(super) fn sampled(mut harness: Harness, handlers: u32, after_request: u32) -> Harness {
    let mut capture = output_host(false);
    capture.plugins = Some(PluginCapture { settled: true, edit_output: handlers, replacer_after_request: after_request, ..Default::default() });
    harness.intent.host = Some(capture);
    harness
}

// The next call the port offers, or the one an answer already delivered; returns its id and wire call.
pub(super) async fn next_call(port: &HostPort, consumer: uuid::Uuid, delivered: &mut Option<HostExchange>) -> (DecimalU64, Value) {
    let call = match delivered.take() {
        Some(call) => call,
        None => port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap(),
    };
    let wire = serde_json::to_value(&call).unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("no host call: {wire}") };
    (id, wire["call"].clone())
}

// Answers the held call and keeps a call the same exchange delivered.
pub(super) async fn answer(port: &HostPort, consumer: uuid::Uuid, id: DecimalU64, text: &str) -> Option<HostExchange> {
    let part = serde_json::from_value(json!({"id": id, "index": 0, "last": true, "text": text})).unwrap();
    let next = port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    matches!(next, HostExchange::Call { .. }).then_some(next)
}

pub(super) async fn replay_multigen(harness: &Harness, mut ready: ReadyOllama, hooks: &[Value]) -> OwnerExecution {
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let mut delivered = None;
    let mut first_revision = None;
    for (index, hook) in hooks.iter().enumerate() {
        let (id, call) = next_call(&port, consumer, &mut delivered).await;
        let chat = harness.conversation();
        let rows = chat["message"].as_array().unwrap();
        let evidence = harness.evidence(&ticket);
        if let Some(state) = hook.get("scriptstate") {
            assert_eq!(call["listenerCommitted"], true);
            assert_eq!(&chat["scriptstate"], state, "variables visible to editoutput {index}");
        } else {
            assert!(call.get("listenerCommitted").is_none());
        }
        if let Some(previous) = hook.get("previous") { assert_eq!(&rows[rows.len() - 2]["data"], previous); }
        // Lose the choice acknowledgement after SQLite commits. The owner first reads what changed during the hook.
        harness.faults(vec![None, Some(Fault::LoseReply)]);
        delivered = answer(&port, consumer, id, &json!({"ok":true,"value":hook["value"]}).to_string()).await;
        assert_eq!(call["text"], hook["text"]);
        let latest = rows.last().unwrap();
        assert_eq!(latest["data"], hook["latest"], "chat visible to editoutput {index}");
        if index == 0 {
            assert!(call.get("processedChoice").is_none());
        } else {
            assert_eq!(call["processedChoice"], hooks[index - 1]["value"]);
            if let Some(role) = hook.get("latestRole") { assert_eq!(&latest["role"], role); }
            assert!(latest.get("responseVariants").is_none());
            assert_eq!(latest["time"], evidence.status.message_time);
            let OutputState::Committed(receipt) = evidence.output else { panic!("missing first choice receipt") };
            assert_eq!(receipt.source_sequence, 1);
            assert_eq!(receipt.output_hash, risunest_sync_wire::hash(latest["data"].as_str().unwrap().as_bytes()));
            first_revision = Some(receipt.receipt_revision);
        }
    }
    let execution = finish(task).await;
    let receipt = execution.output.as_ref().expect("missing completed choice receipt");
    assert_eq!(receipt.source_sequence, 2);
    let refreshed = hooks.last().is_some_and(|hook| hook["postParserRefresh"] == true);
    assert_eq!(receipt.receipt_revision, first_revision.unwrap() + if refreshed { 2 } else { 1 });
    assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt.clone()));
    execution
}

pub(super) async fn replay_lua_continue(harness: &Harness, mut ready: ReadyOllama, original: &Value, suffix: &str) -> OwnerExecution {
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let mut delivered = None;
    let mut expected = original.clone();
    expected["data"] = json!("Temporary tail.");
    let combined = format!("{}{} Combined.", original["data"].as_str().unwrap(), suffix);
    for (text, previous) in [("Discarded first pass.", "Edited"), (combined.as_str(), "Edited before")] {
        let (id, call) = next_call(&port, consumer, &mut delivered).await;
        assert_eq!(call, json!({"kind":"script","mode":"editoutput","text":text,"listenerCommitted":true}));
        let chat = harness.conversation();
        let rows = chat["message"].as_array().unwrap();
        assert_eq!(rows.len(), harness.message_count);
        assert_eq!(rows.last().unwrap(), &expected);
        assert_eq!(rows[rows.len() - 2]["data"], previous);
        assert_eq!(chat["scriptstate"]["$suffix"], suffix.trim());
        assert_eq!(harness.evidence(&ticket).output, OutputState::None);
        delivered = answer(&port, consumer, id, r#"{"ok":true}"#).await;
    }
    assert!(delivered.is_none());
    finish(task).await
}

#[tokio::test]
async fn stop_inside_editoutput_keeps_lua_edits_and_only_the_reply_already_saved() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "seen", value)
        setChat(id, 0, value == "A" and "Changed" or "U")
        if value == "B" then setChat(id, 1, getChatData(id, 1) .. " revised") end
        return value
    end)"#;
    for multiple in [false, true] {
        let provider = if multiple {
            let response = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"A"}},
                {"index":1,"message":{"role":"assistant","content":"B"}}]});
            Reply::Respond { status: "200 OK", body: response.to_string().into_bytes() }
        } else { reply(r#""A""#, None) };
        let server = serve(vec![provider]).await;
        let mut case = json!({"messages":[{"role":"user","data":"U","chatId":"message-a"}],
            "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}});
        if multiple {
            case["root"] = json!({"genTime":2,"openAIKey":"synthetic-key"});
            case["preset"] = json!({"aiModel":"gpt-5.5"});
        }
        let mut harness = sampled(output_harness(&server.origin, &case), 1, 0);
        let mut ready = harness.ready().await;
        if multiple { ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin)); }
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let mut delivered = None;
        let (mut id, call) = next_call(&port, consumer, &mut delivered).await;
        assert_eq!(call, json!({"kind":"script","mode":"editoutput","text":"A","listenerCommitted":true}));
        let chat = harness.conversation();
        assert_eq!(chat["message"], json!([{"role":"user","data":"Changed","chatId":"message-a"}]));
        assert_eq!(chat["scriptstate"]["$seen"], "A");
        assert_eq!(harness.evidence(&ticket).output, OutputState::None);
        let effects = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        let revision = harness.store.revision().unwrap();
        assert!(effects.receipts.iter().any(|r| r.revision == revision));
        for key in [r#"["messages","character","conversation"]"#, r#"["conversation","character","conversation","scriptstate"]"#] {
            assert!(effects.affected_unit_keys.iter().any(|k| k == key));
        }
        let saved = if multiple {
            let value = format!("Saw {}", chat["scriptstate"]["$seen"].as_str().unwrap());
            delivered = answer(&port, consumer, id, &json!({"ok":true,"value":value}).to_string()).await;
            let (next, call) = next_call(&port, consumer, &mut delivered).await;
            id = next;
            assert_eq!(call, json!({"kind":"script","mode":"editoutput","text":"B","listenerCommitted":true,"processedChoice":"Saw A"}));
            let chat = harness.conversation();
            assert_eq!(chat["scriptstate"]["$seen"], "B");
            assert_eq!(chat["message"][0]["data"], "U");
            let row = &chat["message"][1];
            assert_eq!(row["data"], "Saw A revised");
            assert_eq!(row["chatId"], harness.evidence(&ticket).status.message_id);
            assert_eq!(row["generationInfo"]["generationId"], row["chatId"]);
            assert!(row.get("responseVariants").is_none());
            let OutputState::Committed(receipt) = harness.evidence(&ticket).output else { panic!("missing revised reply") };
            assert_eq!(receipt.output_hash, risunest_sync_wire::hash(b"Saw A revised"));
            assert_eq!(receipt.receipt_revision, harness.store.revision().unwrap());
            Some(receipt)
        } else { None };
        let visible = harness.conversation();
        let revision = harness.store.revision().unwrap();
        service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::User).unwrap();
        let closed = port.exchange(consumer, true, Some(id), None, Duration::from_secs(20)).await.unwrap();
        assert!(matches!(closed, HostExchange::Cancelled { .. } | HostExchange::Closed));
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled);
        assert_eq!(execution.output, saved);
        assert_eq!(harness.evidence(&ticket).status.checkpoint.0, u64::from(multiple));
        assert_eq!(harness.conversation(), visible);
        assert_eq!(harness.store.revision().unwrap(), revision);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn a_receive_that_refuses_a_script_write_drops_its_effects_but_not_the_reply() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "seen", value)
        return value .. "!"
    end)"#;
    // Which write the receive refuses: a listener's before any row, the first choice, or a listener's after it. A
    // Continue is held in its first run, which sees only the new text.
    for (held, text, choices, seen) in [
        ("single", "A!", &[][..], Value::Null),
        ("continue", "First A", &[], Value::Null),
        ("first choice", "Saw A", &["Saw A", "B", "C"], json!("A")),
        ("later choice", "Saw A", &["Saw A", "Saw B", "C!"], json!("B")),
    ] {
        for end in ["stop", "restart", "killed", "outlives"] {
            let name = format!("{held}, {end}");
            let release = Arc::new(Notify::new());
            let multiple = !choices.is_empty();
            let server = serve(vec![if multiple {
                let choice = |(index, text): (usize, &&str)| json!({"index":index,"message":{"role":"assistant","content":text}});
                let choices = ["A", "B", "C"].iter().enumerate().map(choice).collect::<Vec<_>>();
                Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() }
            } else { gated(&release, reply(r#""A""#, None)) }]).await;
            let mut case = json!({"messages":[{"role":"user","data":"U","chatId":"message-a"}],
                "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}});
            if multiple {
                case["root"] = json!({"genTime":3,"openAIKey":"synthetic-key"});
                case["preset"] = json!({"aiModel":"gpt-5.5"});
            }
            if held == "continue" {
                case["messages"].as_array_mut().unwrap().push(json!({"role":"char","data":"First ","chatId":"message-b"}));
            }
            let mut harness = sampled(output_harness(&server.origin, &case), 1, 0);
            if held == "continue" { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
            let mut ready = harness.ready().await;
            if multiple { ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin)); }
            let ticket = ready.ticket().clone();
            let port = Arc::<HostPort>::default();
            ready.attach_host_port(|| Some(port.clone()));
            let mut limits = OwnerLimits::production();
            if end == "outlives" { limits.receive_wait = Duration::from_millis(50); }
            let task = harness.execute_with(ready, limits);
            let consumer = uuid::Uuid::new_v4();
            let mut delivered = None;
            let mut pending = None;
            if multiple {
                for index in 0..if held == "first choice" { 1 } else { 2 } {
                    if let Some(id) = pending.take() {
                        delivered = answer(&port, consumer, id, r#"{"ok":true,"value":"Saw A"}"#).await;
                    }
                    let (id, call) = next_call(&port, consumer, &mut delivered).await;
                    assert_eq!(call["text"], ["A!", "B!"][index], "{name}");
                    pending = Some(id);
                }
            } else {
                server.seen().await;
            }
            let before = harness.conversation();
            let receive = begin_receive(&mut harness.store);
            // Without a pending call, the response context is read first.
            let waiting = (end != "outlives").then(|| after_segment(&harness, if multiple { 2 } else { 3 }));
            match pending {
                Some(id) => {
                    let value = if held == "first choice" { "Saw A" } else { "Saw B" };
                    let next = answer(&port, consumer, id, &json!({"ok":true,"value":value}).to_string()).await;
                    assert!(next.is_none(), "{name}");
                }
                None => release.notify_one(),
            }
            if let Some(waiting) = waiting {
                waiting.await;
                if end == "killed" { restart_during_receive(&mut harness.store, &ticket, &receive); }
                else { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            }
            let execution = finish(task).await;
            assert!(execution.result.is_err(), "{name}: {:?}", execution.result);
            if end != "killed" {
                assert!(service::resolve_owner(&mut harness.store, &ticket).is_err(), "{name}");
                assert_eq!(harness.conversation(), before, "{name}");
                finish_receive(&harness.store, &receive);
            }
            // The process that recorded the Stop did not live to record the end.
            let expected = match end { "outlives" => Phase::Failed, "restart" | "killed" => Phase::Interrupted, _ => Phase::Cancelled };
            if end == "restart" {
                restart_owner(&harness.store, &ticket);
                assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, expected, "{name}");
            }
            for _ in 0..2 { assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, expected, "{name}"); }
            let evidence = harness.evidence(&ticket);
            assert_eq!(evidence.failure.is_some(), end == "outlives", "{name}: {:?}", evidence.failure);
            let chat = harness.conversation();
            let messages = chat["message"].as_array().unwrap();
            assert_eq!(messages.len(), 2, "{name}");
            let row = &messages[1];
            assert_eq!((&row["data"], &row["role"]), (&json!(text), &json!("char")), "{name}");
            let saved = row["responseVariants"]["candidates"].as_array().into_iter().flatten()
                .map(|choice| choice["messages"][0]["data"].as_str().unwrap()).collect::<Vec<_>>();
            assert_eq!(saved, choices, "{name}");
            assert_eq!(chat["scriptstate"]["$seen"], seen, "{name}");
            assert_eq!(server.requests().len(), 1, "{name}");
        }
    }
}

// A commit that was held up and went through leaves nothing behind for a later Stop, and neither does one that is held up
// only after it. A Stop during the hold drops what the listener was writing.
#[tokio::test]
async fn a_stop_drops_what_a_waiting_listener_writes_only_while_a_commit_is_held_up() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "busy", "1")
        alertInput(id, "?"):await()
        setChatVar(id, "busy", "0")
        return value .. "!"
    end)"#;
    let mut never = None;
    for held in ["never", "before the stop", "after the stop", "during the stop"] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""A""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"messages":[{"role":"user","data":"U","chatId":"message-a"}],
            "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}}));
        harness.intent.host.as_mut().unwrap().page_calls = true;
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        server.seen().await;
        let stop = |harness: &mut Harness| { service::cancel_generation(&mut harness.store, &ticket).unwrap(); };
        if matches!(held, "before the stop" | "during the stop") {
            let receive = begin_receive(&mut harness.store);
            let waiting = after_segment(&harness, 3);
            release.notify_one();
            waiting.await;
            if held == "during the stop" { stop(&mut harness); }
            finish_receive(&harness.store, &receive);
        } else {
            release.notify_one();
        }
        if held != "during the stop" {
            let consumer = uuid::Uuid::new_v4();
            let id = open_choice_dialog(&port, consumer, "?").await;
            assert_eq!(harness.conversation()["scriptstate"]["$busy"], "1", "{held}");
            stop(&mut harness);
            let receive = (held == "after the stop").then(|| (begin_receive(&mut harness.store), after_segment(&harness, 3)));
            assert!(answer(&port, consumer, id, r#"{"ok":true,"value":""}"#).await.is_none(), "{held}");
            if let Some((receive, waiting)) = receive {
                waiting.await;
                finish_receive(&harness.store, &receive);
            }
        }
        finish(task).await;
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Cancelled, "{held}");
        let busy = harness.conversation()["scriptstate"]["$busy"].clone();
        if held == "during the stop" { assert_eq!(busy, Value::Null); continue; }
        assert_eq!(busy, "0", "{held}");
        let texts: Vec<Value> = harness.messages().iter().map(|row| row["data"].clone()).collect();
        assert_eq!(&texts, never.get_or_insert_with(|| texts.clone()), "{held}");
    }
}

// The write of the listener is held up and goes through, and the Stop comes before the reply is offered.
#[tokio::test]
async fn a_stop_before_a_reply_ends_it_whether_or_not_an_earlier_commit_was_held_up() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "seen", value)
        return value .. "!"
    end)"#;
    let mut ends = Vec::new();
    for held in [false, true] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""A""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"messages":[{"role":"user","data":"U","chatId":"message-a"}],
            "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let receive = held.then(|| begin_receive(&mut harness.store));
        let looks = Arc::new(AtomicUsize::new(0));
        harness.faults((0..16).map(|_| {
            let (ticket, receive, looks) = (ticket.clone(), receive.clone(), looks.clone());
            Some(Fault::After(Box::new(move |store: &mut PersistentStore| {
                let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
                if chat["scriptstate"]["$seen"] == "A" { let _ = service::cancel_generation(store, &ticket); return; }
                // The first of these segments reads the chat, and the others find the receive.
                if let Some(receive) = receive.filter(|_| looks.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 3) { finish_receive(store, &receive); }
            })))
        }).collect());
        release.notify_one();
        finish(task).await;
        let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
        let chat = harness.conversation();
        assert_eq!(chat["scriptstate"]["$seen"], "A", "{held}");
        ends.push((status.phase, chat["message"].as_array().unwrap().iter().map(|row| row["data"].clone()).collect::<Vec<_>>()));
    }
    assert_eq!(ends[0], (Phase::Cancelled, vec![json!("U")]));
    assert_eq!(ends[0], ends[1]);
}

// The reply saved during a receive's wait is older than what a listener stores after it.
#[tokio::test]
async fn a_reply_saved_during_a_receive_does_not_replace_a_later_edit_of_its_row() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        if value ~= "A" then setChat(id, -1, alertInput(id, value):await()) end
        return value .. "-Lua"
    end)"#;
    let choices = ["A", "B", "C"].into_iter().enumerate().map(|(index, content)|
        json!({"index":index,"message":{"role":"assistant","content":content}})).collect::<Vec<_>>();
    let release = Arc::new(Notify::new());
    let body = json!({"choices":choices}).to_string().into_bytes();
    let server = serve(vec![gated(&release, Reply::Respond { status: "200 OK", body })]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"genTime":3,"openAIKey":"synthetic-key"},"preset":{"aiModel":"gpt-5.5"},
        "messages":[{"role":"user","data":"U","chatId":"message-a"}],
        "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}
    }));
    harness.intent.host.as_mut().unwrap().page_calls = true;
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    server.seen().await;
    let receive = begin_receive(&mut harness.store);
    let waiting = after_segment(&harness, 3);
    release.notify_one();
    waiting.await;
    let saved = harness.store.generation_stream_partial(&ticket).unwrap().map(|(_, text)| text);
    assert_eq!(saved.as_deref(), Some("A-Lua"));
    finish_receive(&harness.store, &receive);
    let consumer = uuid::Uuid::new_v4();
    let id = open_choice_dialog(&port, consumer, "B").await;
    assert_eq!(harness.messages()[1]["data"], "A-Lua");
    assert!(answer(&port, consumer, id, r#"{"ok":true,"value":"Edited by B"}"#).await.is_none());
    open_choice_dialog(&port, consumer, "C").await;
    let stored = harness.messages();
    assert_eq!(stored[1]["data"], "Edited by B");
    restart_owner(&harness.store, &ticket);
    assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, Phase::Interrupted);
    assert_eq!(harness.messages(), stored);
    port.exchange(uuid::Uuid::new_v4(), false, None, None, Duration::ZERO).await.unwrap();
    let _ = finish(task).await;
    assert_eq!(harness.messages(), stored);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn lua_choice_wait_keeps_the_completed_listener_on_page_loss() {
    interrupt_lua_choices(false).await;
}

#[tokio::test]
async fn lost_choice_refresh_ack_reports_the_new_receipt_for_unchanged_text() {
    interrupt_lua_choices(true).await;
}

pub(super) async fn open_choice_dialog(port: &HostPort, consumer: uuid::Uuid, message: &str) -> DecimalU64 {
    let (id, call) = next_call(port, consumer, &mut None).await;
    assert_eq!(call, json!({"kind":"dialog","type":"input","msg":message,"deferred":true}));
    show_dialog(port, consumer, id).await;
    id
}

/// Tells that the page shows the question, which it answers later.
pub(super) async fn show_dialog(port: &HostPort, consumer: uuid::Uuid, id: DecimalU64) {
    let opened = serde_json::from_value(json!({"id":id,"index":0,"last":true,"opened":true,"text":""})).unwrap();
    let result = port.exchange(consumer, false, Some(id), Some(opened), Duration::ZERO).await.unwrap();
    assert!(matches!(result, HostExchange::Idle), "{result:?}");
}

async fn interrupt_lua_choices(lose_ack: bool) {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "seen", value)
        if value ~= "A" then
            local edit = alertInput(id, value):await()
            setChatVar(id, "answered", value)
            if edit ~= "" then setChat(id, 0, edit) end
        end
        return value .. "-Lua"
    end)"#;
    let choices = ["A", "B", "C"].into_iter().enumerate().map(|(index, content)|
        json!({"index":index,"message":{"role":"assistant","content":content}})).collect::<Vec<_>>();
    let server = serve(vec![Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() }]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"genTime":3,"openAIKey":"synthetic-key"},"preset":{"aiModel":"gpt-5.5"},
        "messages":[{"role":"char","data":"Earlier","chatId":"message-a"},{"role":"user","data":"U","chatId":"message-b"}],
        "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}
    }));
    harness.intent.host.as_mut().unwrap().page_calls = true;
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let id = open_choice_dialog(&port, consumer, "B").await;
    // What the listener wrote before its dialog is stored, and what it writes after it once it ends.
    assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$seen":"B"}));
    let before = harness.messages();
    assert_eq!(before[2]["data"], "A-Lua");
    assert!(before[2].get("responseVariants").is_none());
    let revision = harness.store.revision().unwrap();

    // The first access is the read after the dialog.
    if lose_ack { harness.faults(vec![None, Some(Fault::LoseAcknowledgement)]); }
    let edit = if lose_ack { "" } else { "Edited by B" };
    let result = answer(&port, consumer, id, &json!({"ok":true,"value":edit}).to_string()).await;
    assert!(result.is_none());
    let execution = if lose_ack {
        tokio::select! {
            done = finish(task) => done,
            next = port.exchange(consumer, true, None, None, Duration::from_secs(60)) => panic!("unexpected next hook: {next:?}"),
        }
    } else {
        open_choice_dialog(&port, consumer, "C").await;
        assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$seen":"C","$answered":"B"}));
        assert_eq!(harness.messages()[0]["data"], edit);
        port.exchange(uuid::Uuid::new_v4(), false, None, None, Duration::ZERO).await.unwrap();
        finish(task).await
    };
    let evidence = harness.evidence(&ticket);
    if lose_ack {
        assert_eq!(phase(&execution), Phase::Failed);
        assert_eq!(evidence.failure, failure("store", Some("listener-commit"), Some("output")));
    } else {
        assert_eq!((phase(&execution), evidence.cancel_decision), (Phase::Failed, None));
        assert_eq!(evidence.failure, failure("plugin", Some("lost"), Some("output")));
    }
    assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$seen":if lose_ack { "B" } else { "C" },"$answered":"B"}));
    let mut expected = before;
    if !lose_ack { expected[0]["data"] = json!(edit); }
    assert_eq!(harness.messages(), expected);
    let OutputState::Committed(saved) = evidence.output else { panic!("missing first choice") };
    assert_eq!(saved.source_sequence, 1);
    assert_eq!(saved.receipt_revision, revision + if lose_ack { 1 } else { 2 });
    assert_eq!(harness.store.revision().unwrap(), saved.receipt_revision);
    assert_eq!(execution.output, Some(saved));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn igp_uses_final_choices_and_preserves_reroll_on_stop_or_lost_ack() {
    for stop in [false, true] {
        let release = Arc::new(Notify::new());
        let primary = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"A"}},
            {"index":1,"message":{"role":"assistant","content":"B"}}]});
        let server = serve(vec![Reply::Respond { status: "200 OK", body: primary.to_string().into_bytes() },
            if stop { Reply::HoldHeaders } else { gated(&release, reply(r#""[extra]""#, None)) }]).await;
        let mut harness = sampled(output_harness(&server.origin, &json!({
            "root":{"genTime":2,"openAIKey":"synthetic-key","subModel":"ollama-hosted",
                "igpPrompt":"<|im_start|>user\nReply: {{lastmessage}} / {{dictelement::{{arrayelement::{{charhistory}}::-1}}::chatId}}<|im_end|>"},
            "preset":{"aiModel":"gpt-5.5"},
            "character":{"triggerscript":[{"type":"output","conditions":[],"effect":[{
                "type":"v2ModifyChat","index":"3","indexType":"value","value":"Final.","valueType":"value","indent":0
            }]}]},
            "conversation":{"rerollRecovery":{"phase":"generating","attemptId":"synthetic-reroll","startIndex":3,
                "anchorId":"message-c","original":[{"role":"char","data":"Original.","chatId":"original"}],
                "responseCount":1,"outputs":{}}}
        })), 1, 0);
        harness.intent.host.as_mut().unwrap().page_calls = true;
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let mut delivered = None;
        for text in ["A", "B"] {
            let (id, call) = next_call(&port, consumer, &mut delivered).await;
            assert_eq!(call["text"], text);
            if text == "B" { assert_eq!(harness.messages()[3]["data"], "A!"); }
            delivered = answer(&port, consumer, id, &json!({"ok":true,"value":format!("{text}!")}).to_string()).await;
        }
        let (id, call) = next_call(&port, consumer, &mut delivered).await;
        let mut expected = harness.conversation();
        assert_eq!(expected["message"].as_array().unwrap().len(), 4);
        let row = &expected["message"][3];
        let key = row["chatId"].as_str().unwrap().to_owned();
        assert_eq!(call, json!({"kind":"igpPrimary","messageId":key,"outputHash":risunest_sync_wire::hash(b"Final.")}));
        assert_eq!(row["data"], "Final.");
        assert_eq!(row["responseVariants"]["groupId"], key);
        let candidates = row["responseVariants"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["messages"][0]["data"], "A!");
        assert_eq!(candidates[1]["messages"][0]["data"], "B!");
        assert_eq!(&expected["rerollRecovery"]["outputs"][&key], row);
        assert!(matches!(harness.evidence(&ticket).output, OutputState::Committed(receipt) if receipt.source_sequence == 2));
        assert_eq!(server.requests().len(), 1);
        assert!(answer(&port, consumer, id, r#"{"ok":true}"#).await.is_none());
        while server.requests().len() < 2 { server.seen().await; }
        let body: Value = serde_json::from_slice(&server.requests()[1].body).unwrap();
        assert_eq!(body["messages"], json!([{"role":"user","content":format!("Reply: Final. / {key}")}]));
        if stop {
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        } else {
            harness.faults(vec![Some(Fault::LoseReply)]);
            release.notify_one();
            expected["message"][3]["data"] = json!("Final.[extra]");
            expected["rerollRecovery"]["outputs"][&key] = expected["message"][3].clone();
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        let receipt = execution.output.unwrap();
        assert_eq!(receipt.source_sequence, if stop { 2 } else { 3 });
        assert_eq!(receipt.output_hash, risunest_sync_wire::hash(expected["message"][3]["data"].as_str().unwrap().as_bytes()));
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Completed);
        assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt));
        assert_eq!(harness.conversation(), expected);
        assert_eq!(server.requests().len(), 2);
    }
}

// What the WebView answers for a recorded chain: no value for unchanged text, the new text, `false` for a result that
// is not text, or the thrown message.
fn chain_answer(entry: &Value) -> String {
    match (entry.get("thrown"), &entry["result"]) {
        (Some(message), _) => json!({"ok": false, "message": message}),
        (None, result) if result == &entry["text"] => json!({"ok": true}),
        (None, Value::String(text)) => json!({"ok": true, "value": text}),
        _ => json!({"ok": true, "value": false}),
    }.to_string()
}

#[tokio::test]
async fn editoutput_owner_matches_the_typescript_ollama_oracle() {
    use sha2::{Digest, Sha256};
    let oracle: Value = serde_json::from_slice(EXPECTED).unwrap();
    assert_eq!(oracle["generator"], "benchmarks/generation-send/ollama-editoutput-oracle.test.ts");
    assert_eq!(oracle["fixtureSha256"], hex::encode(Sha256::digest(CASES)));
    let cases: Value = serde_json::from_slice(CASES).unwrap();
    assert_eq!(oracle["schema"], cases["schema"]);
    let definitions = cases["cases"].as_array().unwrap();
    let recordings = oracle["cases"].as_array().unwrap();
    assert_eq!(recordings.len(), definitions.len());
    let baseline = &recordings[0]["result"]["database"];
    assert!(baseline.is_object());
    for (definition, recording) in definitions.iter().zip(recordings) {
        assert_eq!(definition["id"], recording["id"]);
        let id = definition["id"].as_str().unwrap();
        let expected = &recording["result"];
        let handlers = u32::try_from(definition["handlers"].as_array().unwrap().len()).unwrap();
        let after_request = definition["afterRequest"].as_str();
        let continuing = definition["continue"] == true;
        let chunks = definition.get("stream").and_then(Value::as_array);
        // Each chunk waits for its release, as each TS row step does, and a cut stream's body ends without `done`.
        let gates: Vec<_> = chunks.into_iter().flatten().map(|_| Arc::new(Notify::new())).collect();
        let done = |index: usize| definition["cut"] != true && index + 1 == gates.len();
        let server = serve(vec![match chunks {
            Some(chunks) => Reply::Stream(chunks.iter().zip(&gates).enumerate().map(|(index, (chunk, gate))| (stream_line(
                &json!({"message": {"role": "assistant", "content": chunk}, "done": done(index)})), Some(gate.clone()))).collect()),
            None => reply(r#""  Synthetic editoutput oracle reply.  ""#, None),
        }]).await;
        let mut database = expected.get("database").unwrap_or(baseline).clone();
        database["ollamaURL"] = json!(server.origin);
        let mut harness = sampled(setup_database(database), handlers, u32::from(after_request.is_some()));
        harness.intent.host.as_mut().unwrap().cbs = Some(crate::cbs_records::CbsHost { screen_width: 1024, ..page_cbs() });
        if continuing { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
        let before = harness.messages();
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| {
            assert!(handlers != 0 || after_request.is_some(), "{id}: a send without an eligible hook opened an exchange port");
            Some(port.clone())
        });
        let owner = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let mut delivered = None;
        if after_request.is_some() {
            let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
            let recorded = &expected["after"][0];
            assert_eq!((&call["kind"], &call["text"]), (&json!("replacerAfterRequest"), &recorded["input"]), "{id}");
            let reply = match &recorded["output"] {
                Value::String(text) => json!({"ok": true, "value": text}),
                other => json!({"ok": false, "fallbackText": other.to_string()}),
            };
            delivered = answer(&port, consumer, call_id, &reply.to_string()).await;
        }
        let entries = expected["entries"].as_array().unwrap();
        // A non-text afterRequest result fails `processOutput` before any handler runs.
        assert_eq!(entries.is_empty(), handlers == 0 || after_request == Some("number"), "{id}");
        let live = match chunks {
            Some(_) => {
                server.seen().await;
                Some(owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap())
            }
            None => None,
        };
        for (index, entry) in entries.iter().enumerate() {
            // A display read waiting for text is the demand under which a partial snapshot runs its handlers.
            let read = live.as_ref().filter(|_| index + 1 < gates.len()).map(|live| {
                let (reader, have) = (live.clone(), u64::try_from(index).unwrap());
                tokio::spawn(async move { reader.read(Some(have), Duration::from_secs(20), None).await })
            });
            if let Some(live) = &live {
                if read.is_some() { live.wait_for_reader(u64::try_from(index).unwrap() + 1).await; }
                gates[index].notify_one();
            }
            let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
            let mut expected_call = json!({"kind": "script", "mode": "editoutput", "text": entry["text"]});
            if chunks.is_some() && !continuing {
                let status = harness.evidence(&ticket).status;
                let previous = if index == 0 { "" } else { entries[index - 1]["result"].as_str().unwrap() };
                expected_call["transient"] = json!({"index":before.len(),"chatId":status.message_id,
                    "saying":"character","time":status.message_time,"data":previous});
            }
            assert_eq!(call, expected_call, "{id} pass {index}");
            assert_eq!(server.requests().len(), 1, "{id}");
            assert_eq!(harness.messages(), before, "{id}: output was committed before its handlers ran");
            if matches!(id, "stop" | "stream-stop") && index + 1 == entries.len() {
                // The handler stops the send while it runs, as Stop does.
                service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::User).unwrap();
                let seen = port.exchange(consumer, true, Some(call_id), None, Duration::from_secs(20)).await.unwrap();
                assert!(matches!(seen, HostExchange::Cancelled { .. } | HostExchange::Closed), "{id}: {seen:?}");
                break;
            }
            delivered = answer(&port, consumer, call_id, &chain_answer(entry)).await;
            if let (Some(read), None) = (read, entry.get("thrown")) {
                // The read returns the processed partial.
                let update = tokio::time::timeout(Duration::from_secs(20), read).await.unwrap().unwrap();
                assert_eq!(serde_json::to_value(update).unwrap()["closed"], false, "{id}");
                assert_eq!(live.as_ref().unwrap().newest().as_deref(), entry["result"].as_str(), "{id}");
            }
        }
        let execution = finish(owner).await;
        // Each run crosses the port once, whatever the number of handlers in its chain.
        assert!(delivered.is_none(), "{id}: {delivered:?}");
        let rest = port.exchange(consumer, true, None, None, Duration::ZERO).await.unwrap();
        assert!(matches!(rest, HostExchange::Idle | HostExchange::Closed), "{id}: {rest:?}");
        let requests = server.requests();
        let actual: Vec<_> = requests.iter().map(|request| std::str::from_utf8(&request.body).unwrap()).collect();
        assert_eq!(json!(actual), expected["requests"], "{id}");
        // TS writes from the first row the send may change: the continued row, or a new one.
        let rows = harness.messages();
        let start = before.len() - usize::from(continuing);
        assert_eq!(&rows[..start], &before[..start], "{id}");
        // Native keeps the last processed text when a streamed chain fails where TS stores that snapshot unprocessed
        // (accepted `stream-processing-fallback`).
        let written = match id {
            "stream-throw" | "stream-throw-last" => json!([entries[entries.len() - 2]["result"]]),
            _ => expected["written"].clone(),
        };
        assert_eq!(json!(rows[start..].iter().map(|row| &row["data"]).collect::<Vec<_>>()), written, "{id}");
        if expected["completed"] == true {
            assert_eq!(phase(&execution), Phase::Completed, "{id}");
            assert!(execution.diagnostic.is_none(), "{id}");
            if !continuing { assert_output_row(&harness, &ticket, &execution, written[0].as_str().unwrap()); }
            continue;
        }
        if id == "stop" {
            assert_eq!(phase(&execution), Phase::Cancelled, "{id}");
            assert!(execution.output.is_none() && execution.diagnostic.is_none(), "{id}");
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User), "{id}");
            continue;
        }
        if id == "stream-stop" {
            // Stop keeps the processed text the display showed.
            assert_eq!(phase(&execution), Phase::Cancelled, "{id}");
            assert!(execution.diagnostic.is_none(), "{id}");
            assert_output_row(&harness, &ticket, &execution, expected["written"][0].as_str().unwrap());
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User), "{id}");
            continue;
        }
        assert_eq!(phase(&execution), Phase::Failed, "{id}");
        let receipt = execution.output.as_ref().expect("the stored fallback row has an output receipt");
        assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt.clone()), "{id}");
        if id == "stream-cut" {
            // The handlers ran on the text received before the body ended without `done`, with no read waiting for it.
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            assert_eq!(Some(&diagnostic.failure), failure("sdk", None, Some("sdk-iterator")).as_ref(), "{id}");
            assert_eq!(diagnostic.message.as_deref().map(String::from_utf16_lossy).as_deref(), expected["error"].as_str(), "{id}");
            continue;
        }
        let thrown = entries.last().is_some_and(|entry| entry.get("thrown").is_some());
        let (cause, stage) = match (after_request, thrown) {
            (Some("number"), _) => ("result", "replacer-after"),
            (_, true) => ("thrown", "output"),
            _ => ("result", "output"),
        };
        let diagnostic = execution.diagnostic.as_ref().unwrap();
        assert_eq!(Some(&diagnostic.failure), failure("plugin", Some(cause), Some(stage)).as_ref(), "{id}");
        if thrown {
            assert_eq!(diagnostic.message.as_deref().map(String::from_utf16_lossy).as_deref(), expected["error"].as_str(), "{id}");
        } else {
            // TS fails with JavaScript's error for the value it could not read; native shows the route's own text.
            assert!(expected["error"].is_string() && diagnostic.message.is_none(), "{id}");
        }
    }
}

#[tokio::test]
async fn continue_stores_the_text_editoutput_returns() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let listener = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "prior", getChatData(id, -1))
        setChat(id, -2, getChatData(id, -2) .. " edited")
        setChat(id, -1, "Temporary tail")
        return value
    end)"#;
    for (streamed, preview) in [(false, false), (true, false), (true, true)] {
        let terminal = Arc::new(Notify::new());
        let server = serve(vec![if preview {
            Reply::Stream(vec![
                (stream_line(&json!({"message":{"content":" con"},"done":false})), None),
                (stream_line(&json!({"message":{"content":"tinued."},"done":true})), Some(terminal.clone())),
            ])
        } else if streamed {
            Reply::Stream(vec![(stream_line(&json!({"message":{"content":" continued."},"done":true})), None)])
        } else {
            reply(r#"" continued.""#, None)
        }]).await;
        let mut harness = sampled(output_harness(&server.origin, &json!({
            "root":{"useStreaming":streamed},
            "character":{"triggerscript":if preview { json!([{"type":"manual","comment":"","conditions":[],"effect":[
                {"type":"triggerlua","code":listener}
            ]}]) } else { json!([]) }},
            "conversation":{"scriptstate":{"$mood":"old"}},
            "messages":[{"role":"user","data":"Question","chatId":"a"},
                {"role":"char","data":"Base","chatId":"b","saying":"character","time":100}]
        })), 1, 0);
        harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let owner = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let mut delivered = None;
        let mut tail = json!({"index":1,"chatId":"b","saying":"character","time":100,"data":"Base","replaceTail":true});
        if preview {
            server.seen().await;
            let scope = owner::scope(&harness.store).unwrap();
            let live = owner::stream_output(&scope, &ticket).unwrap();
            assert_eq!(unread_text(&live, 0).await, "Base con");
            let reader = live.clone();
            let read = tokio::spawn(async move { reader.read(Some(0), Duration::from_secs(20), None).await });
            let (id, call) = next_call(&port, consumer, &mut delivered).await;
            assert_eq!(call["text"], "Base con");
            assert_eq!(call["transient"], tail);
            assert!(harness.conversation()["scriptstate"].get("$prior").is_none());
            assert_eq!(harness.messages()[0]["data"], "Question");
            let variables = port.script_variables(consumer, id.0).expect("held Continue editoutput");
            let issued = harness.store.generation_execution(&ticket).unwrap().unwrap();
            let holder = owner::request_patch_owner(&scope, &ticket, &issued.lifecycle_id).unwrap();
            let patch = generation::GenerationRequestPatch {
                request_id: uuid::Uuid::new_v4().to_string(), expected_revision: harness.store.revision().unwrap(),
                character_id: "character".into(), conversation_id: "conversation".into(), conversations: vec![],
                unit_mutations: vec![lww::UnitMutation::Set {
                    key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(),
                    value: json!({"$mood":"old","$seen":"Base"}),
                }],
            };
            harness.store.generation_script_patch(&holder, patch, &mut variables.lock()).unwrap();
            delivered = answer(&port, consumer, id, r#"{"ok":true,"value":"Edited preview"}"#).await;
            read.await.unwrap();
            assert_eq!(live.newest().as_deref(), Some("Edited preview"));
            tail["data"] = json!("Edited preview");
            terminal.notify_one();
        } else if !streamed {
            let (id, call) = next_call(&port, consumer, &mut delivered).await;
            assert_eq!(call["text"], "continued.");
            delivered = answer(&port, consumer, id, r#"{"ok":true}"#).await;
        }
        let (id, call) = next_call(&port, consumer, &mut delivered).await;
        assert_eq!(call["text"], "Base continued.");
        if streamed {
            assert_eq!(call["transient"], tail);
            assert_eq!(harness.messages()[1]["data"], "Base");
        }
        if preview {
            assert_eq!(call["listenerCommitted"], true);
            assert_eq!(harness.conversation()["scriptstate"]["$prior"], "Edited preview");
            assert_eq!(harness.messages()[0]["data"], "Question edited");
        }
        let edited = "Base continued. Edited by the plugin.";
        assert!(answer(&port, consumer, id, &json!({"ok":true,"value":edited}).to_string()).await.is_none());
        let execution = finish(owner).await;
        assert_eq!(phase(&execution), Phase::Completed, "streamed={streamed} preview={preview}: {:?}", execution.diagnostic);
        let rows = harness.messages();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["data"], edited);
        if streamed { assert_eq!(rows[1]["chatId"], "b"); }
        if preview {
            assert_eq!(rows[0]["data"], "Question edited");
            assert_eq!(harness.conversation()["scriptstate"]["$prior"], "Edited preview");
            assert_eq!(harness.conversation()["scriptstate"]["$seen"], "Base");
        }
        assert_eq!(harness.conversation()["scriptstate"]["$mood"], "old");
        assert_eq!(server.requests().len(), 1);
    }
}

// Without a port, a reply whose handlers cannot run is stored as received and the send fails as when the WebView that
// would run them is gone.
#[tokio::test]
async fn an_editoutput_call_without_a_port_stores_the_reply_and_fails_as_a_lost_document() {
    let server = serve(vec![reply(r#""  Synthetic reply.  ""#, None)]).await;
    let mut harness = sampled(setup(&server.origin, json!({}), None), 2, 0);
    let before = harness.messages();
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    let rows = harness.messages();
    assert_eq!((&rows[..before.len()], rows.len()), (before.as_slice(), before.len() + 1));
    assert_eq!(rows.last().unwrap()["data"], "Synthetic reply.");
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!(Some(&diagnostic.failure), failure("plugin", Some("lost"), Some("output")).as_ref());
    assert_eq!(diagnostic.message.as_deref().map(String::from_utf16_lossy).as_deref(), Some("Plugin sandbox terminated"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn buffered_repeat_back_targets_only_the_continued_row() {
    // The response oracle's script-repeat-back-new and continue-repeat-back use the same rule.
    for continuing in [false, true] {
        let server = serve(vec![reply(r#"" Reply.""#, None)]).await;
        let mut messages = text_fixture()["messages"].clone();
        if continuing {
            messages.as_array_mut().unwrap().push(json!({"role":"char","data":"Prefix:","chatId":"continue-base","saying":"character","time":100}));
        }
        let mut harness = output_harness(&server.origin, &json!({
            "messages":messages, "character":{"customscript":[output_rule("First", "@@repeat_back end")]}
        }));
        if continuing { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_eq!(server.requests().len(), 1);
        let rows = harness.messages();
        let before = messages.as_array().unwrap();
        assert_eq!(&rows[..rows.len() - 1], &before[..before.len() - usize::from(continuing)]);
        if continuing {
            assert_eq!(rows.last().unwrap()["data"], "Prefix: Reply.First");
        } else {
            assert_output_row(&harness, &ticket, &execution, "Reply.");
        }
    }
}

#[tokio::test]
async fn stopped_repeat_back_keeps_the_loaded_windows_alternate_greeting() {
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Partial."},"done":false})), None),
        (stream_line(&json!({"message":{"content":"Never sent."},"done":true})), Some(Arc::new(Notify::new()))),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"useStreaming":true}, "conversation":{"fmIndex":0},
        "character":{"customscript":[{"type":"editoutput","in":"Hidden|Alternate|Synthetic","out":"X end_nl","flag":"g<repeat_back>","ableFlag":true}]},
        "messages":[{"role":"char","data":"Hidden.","chatId":"old"},
            {"role":"user","data":"Reset.","chatId":"reset","disabled":"allBefore"},
            {"role":"user","data":"Question.","chatId":"question"}]
    }));
    harness.intent.history_window = Some(crate::native_generation::inputs::HistoryWindowRequest { multiplier: 1.0 });
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*live_text(&live).await, "Partial.\nAlternate");
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    assert_eq!(server.requests().len(), 1);
    assert_output_row(&harness, &ticket, &execution, "Partial.\nAlternate");
}

// What Stop or a restart stores of a reply once it has more than `after`.
async fn unread_text(live: &super::super::live_output::LiveOutput, after: u64) -> String {
    assert!(tokio::time::timeout(Duration::from_secs(20), live.wait_for_publication(after)).await.unwrap());
    live.checkpoint_snapshot().unwrap().1.text.to_string()
}

// Partial text waits for a display read, and a read that arrives while the provider is silent takes it at once.
#[tokio::test]
async fn a_display_read_during_provider_silence_runs_the_handlers_on_the_pending_partial() {
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message": {"content": "Synthetic"}, "done": false})), None),
        (stream_line(&json!({"message": {"content": " reply."}, "done": true})), Some(terminal.clone())),
    ])]).await;
    let mut window: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-owner-window-response.json")).unwrap();
    window["messages"][2]["data"] = json!("Seed [visible]");
    window["messages"][3]["data"] = json!("Question [user]");
    let mut harness = sampled(output_harness(&server.origin, &json!({
        "root":{"useStreaming":true}, "messages":window["messages"],
        "character":{"customscript":[output_rule(r"\[visible\]|\[user\]", "@@repeat_back end_nl")]}
    })), 1, 0);
    harness.intent.history_window = Some(crate::native_generation::inputs::HistoryWindowRequest { multiplier: 1.0 });
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let owner = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    // The provider stays silent past the display interval before anything reads the reply, which is kept as it came.
    assert_eq!(unread_text(&live, 0).await, "Synthetic");
    assert!(live.newest().is_none());
    tokio::time::sleep(Duration::from_millis(250)).await;
    let consumer = uuid::Uuid::new_v4();
    assert!(matches!(port.exchange(consumer, true, None, None, Duration::ZERO).await.unwrap(), HostExchange::Idle));
    let reader = live.clone();
    let read = tokio::spawn(async move { reader.read(Some(0), Duration::from_secs(20), None).await });
    let mut delivered = None;
    let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
    assert_eq!(call["text"], "Synthetic");
    delivered = answer(&port, consumer, call_id, r#"{"ok":true,"value":"Synthetic [edited]"}"#).await;
    tokio::time::timeout(Duration::from_secs(20), read).await.unwrap().unwrap();
    assert_eq!(live.newest().as_deref(), Some("Synthetic [edited]\n[visible]"));
    terminal.notify_one();
    let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
    assert_eq!(call["text"], "Synthetic reply.");
    assert_eq!(call["transient"]["index"], harness.message_count);
    assert_eq!(call["transient"]["data"], "Synthetic [edited]\n[visible]");
    assert!(answer(&port, consumer, call_id, r#"{"ok":true,"value":"Synthetic reply. [edited]"}"#).await.is_none());
    let execution = finish(owner).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(server.requests().len(), 1);
    assert_output_row(&harness, &ticket, &execution, "Synthetic reply. [edited]\n[visible]");
}

// The view showed the first text. Pressed in that chat, Stop keeps what the view shows, also while handlers run on more.
// Pressed elsewhere it keeps all that was received, which a listener that ends in time still edits.
#[tokio::test]
async fn a_stop_keeps_what_its_chat_shows_and_all_the_text_of_a_chat_that_was_left() {
    use crate::{native_generation::commands, persistent_store::PersistentStoreState};
    use tauri::Manager;

    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for (handler, at, on_screen, elsewhere) in [
        ("none", "unread", "One,", "One, two!"),
        ("lua", "unread", "One, (edited)", "One, two. (edited)"),
        ("lua", "idle", "One, (edited)", "One, two. (edited)"),
        ("slow", "running", "One, (edited)", "One, two. (edited)"),
        ("slow", "last", "One, (edited)", "One, two. (edited)"),
        ("slow", "ended", "One, (edited)", "One, two. (edited)"),
        ("late", "unread", "One, (edited)", "One, two."),
        ("late", "last", "One, (edited)", "One, two."),
        ("hides", "unread", "One,", "One,"),
        ("hides", "returned", "One,", "One,"),
        ("plugin", "unread", "One, (edited)", "One, two."),
        ("plugin", "idle", "One, (edited)", "One, two."),
        ("plugin", "running", "One, (edited)", "One, two."),
        ("plugin", "last", "One, (edited)", "One, two."),
        ("plugin", "repeated", "One, (edited)", "One, two."),
        ("busy", "beyond", "One, (edited)", "One, two. three. (edited)"),
        ("late", "beyond", "One, (edited)", "One, two. three."),
        ("plugin", "beyond", "One, (edited)", "One, two. three."),
        ("plugin", "saved", "One, (edited)", "One, two. three."),
    ] { for (shown, stored) in [(true, on_screen), (false, elsewhere)] {
        let case = format!("{handler}, {at}, on screen={shown}");
        let (second, last) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let beyond = matches!(at, "beyond" | "saved");
        let mut steps = vec![
            (stream_line(&json!({"message":{"content":"One,"},"done":false})), None),
            (stream_line(&json!({"message":{"content":" two."},"done":false})), Some(second.clone())),
            (stream_line(&json!({"message":{"content":if beyond { " three." } else { "" }},"done":!beyond})), Some(last.clone())),
        ];
        // The provider would go on.
        if beyond { steps.push((Vec::new(), Some(Arc::default()))); }
        let server = serve(vec![Reply::Stream(steps)]).await;
        let plugin = handler == "plugin";
        let wait = match handler { "slow" => 400, "busy" => 1000, "late" => 3000, _ => 0 };
        let code = format!(r#"listenEdit("editOutput", function(id, value)
            if "{handler}" == "hides" then return (string.gsub(value, " two.", "")) end
            if {wait} > 0 and value ~= "One," and not ("{handler}" == "busy" and value ~= "One, two.") then sleep(id, {wait}):await() end
            return value .. " (edited)"
        end)"#);
        let harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{
            "customscript":if handler == "none" { json!([output_rule(r"two\.", "two!")]) } else { json!([]) },
            "triggerscript":if plugin || handler == "none" { json!([]) }
                else { json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]) },
        }}));
        let mut harness = if plugin { sampled(harness, 1, 0) } else { harness };
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        if plugin { ready.attach_host_port(|| Some(port.clone())); }
        let mut limits = OwnerLimits::production();
        limits.stream_checkpoint_interval = Duration::from_millis(10);
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(PersistentStore::open(harness.directory.path()).unwrap()));
        let owner = harness.execute_with(ready, limits);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let read = |have| { let live = live.clone(); tokio::spawn(async move { live.read(Some(have), Duration::from_secs(20), None).await }) };
        let first = read(0);
        let consumer = uuid::Uuid::new_v4();
        if plugin {
            let (id, _) = next_call(&port, consumer, &mut None).await;
            answer(&port, consumer, id, r#"{"ok":true,"value":"One, (edited)"}"#).await;
        }
        first.await.unwrap();
        let (seen, _, _) = live.checkpoint_snapshot().unwrap();
        second.notify_one();
        if matches!(at, "running" | "repeated") || beyond { drop(read(1)); } else { live.wait_for_unread().await; }
        if at == "last" { last.notify_one(); }
        if matches!(at, "idle" | "returned" | "ended") {
            // This is also what a restart finds, should the app die here.
            assert_eq!(unread_text(&live, seen).await, "One, two.", "{case}");
            assert_eq!(wait_for_partial(&harness.store, &ticket, seen + 1).await, "One, two.", "{case}");
        }
        match at {
            // The listener answers for a chat that is on screen again, with the text that was there.
            "returned" => {
                read(1).await.unwrap();
                assert_eq!(live.checkpoint_snapshot().unwrap().1.text.as_ref(), on_screen, "{case}");
            }
            // The end repeats the text that no read came for, and the listener has yet to see it.
            "ended" => {
                last.notify_one();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            "running" | "last" | "beyond" | "saved" if plugin => { next_call(&port, consumer, &mut None).await; }
            // The end brings no text besides the one that the listener works on.
            "repeated" => {
                next_call(&port, consumer, &mut None).await;
                last.notify_one();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            "running" | "last" | "beyond" => live.wait_for_kept().await,
            _ => {}
        }
        if beyond {
            last.notify_one();
            live.wait_for_arrival().await;
            assert_eq!(live.newest().as_deref(), Some("One, (edited)"), "{case}: the stream waits for its handler");
        }
        if at == "saved" { assert_eq!(wait_for_partial(&harness.store, &ticket, seen + 1).await, "One, two. three.", "{case}"); }
        let serving = (plugin && matches!(at, "unread" | "idle")).then(|| {
            let port = port.clone();
            tokio::spawn(async move { port.exchange(consumer, true, None, None, Duration::from_secs(1)).await.unwrap() })
        });
        let pressed = std::time::Instant::now();
        let stop = tokio::spawn(commands::cancel_with_policy(app.handle().clone(), ticket.clone(), CancelReason::User, false, Some(shown)));
        if !matches!(at, "last" | "ended" | "repeated") { server.stream_closed().await; }
        if (handler, at, shown) == ("late", "unread", false) { assert!(!stop.is_finished(), "the provider is left before the listener ends"); }
        stop.await.unwrap().unwrap();
        if plugin {
            assert!(pressed.elapsed() < owner::STREAM_STOP_LIMIT / 2, "{case}: a page that stopped serving its plugins is not waited for");
            let next = match serving {
                Some(serving) => serving.await.unwrap(),
                None => port.exchange(consumer, true, None, None, Duration::ZERO).await.unwrap(),
            };
            assert!(!matches!(next, HostExchange::Call { .. }), "{case}: {next:?}");
        }
        let execution = finish(owner).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{case}: {:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, stored);
        assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User), "{case}");
    } }
}

// Stop waited for the last pass and cancels next. No output trigger starts in between, and neither do an image or the
// request after a reply, which cost money. A cancel that never comes holds the reply for a bounded time only. In the middle
// of a stream ("early") Stop has given up the request, so the reply ends without the cancel as well.
#[tokio::test]
async fn nothing_starts_between_the_last_pass_and_the_cancel_of_the_stop_that_waited_for_it() {
    use crate::{native_generation::commands, persistent_store::PersistentStoreState};
    use tauri::Manager;

    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for (next, cancelled) in [("trigger", true), ("igp", true), ("image", true), ("trigger", false), ("igp", false),
        ("early", false), ("running", true)] {
        let case = format!("{next}, cancelled={cancelled}");
        let end = if next == "image" { r#" two <ImgGen="rain">."# } else { " two." };
        let last = Arc::new(Notify::new());
        let server = serve(vec![Reply::Stream(vec![
            (stream_line(&json!({"message":{"content":"One,"},"done":false})), None),
            (stream_line(&json!({"message":{"content":end},"done":next != "early"})), Some(last.clone())),
            (Vec::new(), (next == "early").then(Arc::default)),
        ]), if next == "running" { Reply::HoldHeaders } else { reply(r#"" More.""#, None) }]).await;
        let edit = r#"listenEdit("editOutput", function(id, value)
            if value ~= "One," then sleep(id, 200):await() end
            return value .. " (edited)"
        end)"#;
        let mut root = json!({"useStreaming":true,"subModel":"ollama-hosted"});
        let mut triggers = json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":edit}]}]);
        if next == "igp" { root["igpPrompt"] = json!("<|im_start|>user\nDescribe {{lastmessage}}<|im_end|>"); } else if next != "image" {
            triggers.as_array_mut().unwrap().push(json!({"type":"output","comment":"","conditions":[],"effect":[
                {"type":"v2SetVar","operator":"=","var":"started","valueType":"value","value":"yes","indent":0},
                {"type":"v2RunLLM","model":"submodel","value":"Describe","valueType":"value","outputVar":"answer","indent":0}]}));
        }
        let mut harness = output_harness(&server.origin, &json!({"root":root,"character":{"lowLevelAccess":true,"customscript":[],
            "viewScreen":if next == "image" { "imggen" } else { "none" },"inlayViewScreen":next == "image","triggerscript":triggers}}));
        harness.intent.host.as_mut().unwrap().page_calls = next == "image";
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| (next == "image").then(|| port.clone()));
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(PersistentStore::open(harness.directory.path()).unwrap()));
        let owner = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        live.read(Some(0), Duration::from_secs(20), None).await;
        last.notify_one();
        let started = || harness.conversation()["scriptstate"]["$started"] == "yes";
        if next == "running" {
            while server.requests().len() < 2 { server.seen().await; }
        } else {
            live.wait_for_kept().await;
            let pressed = std::time::Instant::now();
            live.stop(false, owner::STREAM_STOP_LIMIT).await;
            assert!(pressed.elapsed() < owner::STREAM_STOP_LIMIT, "{case}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!((server.requests().len(), started(), owner.is_finished()), (1, false, false), "{case}");
            assert!(matches!(port.exchange(uuid::Uuid::new_v4(), true, None, None, Duration::ZERO).await.unwrap(), HostExchange::Idle), "{case}");
        }
        if cancelled {
            commands::cancel_with_policy(app.handle().clone(), ticket.clone(), CancelReason::User, false, Some(false)).await.unwrap();
        }
        let execution = finish(owner).await;
        let ended = cancelled || next == "early";
        assert_eq!(phase(&execution), if ended { Phase::Cancelled } else { Phase::Completed }, "{case}: {:?}", execution.diagnostic);
        let more = !ended || next == "running";
        assert_eq!((server.requests().len(), started()), (if more { 2 } else { 1 }, more && next != "igp"), "{case}");
        let text = harness.messages().last().unwrap()["data"].clone();
        assert_eq!(text, format!("One,{end} (edited){}", if more && next == "igp" { " More." } else { "" }), "{case}");
    }
}

#[tokio::test]
async fn streamed_lua_edits_use_the_previous_publication_and_only_commit_at_terminal() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let script = |kind: &str, code: &str| json!([{"type":kind,"comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
    let card = r#"
        listenEdit("editOutput", function(id, value, meta)
            local rows = getFullChat(id)
            local slot = rows[meta.index + 1]
            if #rows ~= meta.index + 1 or slot.role ~= "char" then return "Missing reply slot" end
            setChatVar(id, "slot", slot.chatId)
            setChatVar(id, "at", string.format("%d", slot.time))
            setChatVar(id, "seen", getChatVar(id, "seen") .. value)
            setChat(id, -2, getChatData(id, -2) .. value .. "{{setvar::parsed::yes}}")
            setChat(id, -1, "MARK")
            return value .. "[" .. slot.data .. "]"
        end)
        function onOutput(id)
            setChatVar(id, "post", getChatVar(id, "post") .. getChatVar(id, "parsed") .. ":" .. getChatData(id, -1))
        end
    "#;
    let module = script("start", r#"listenEdit("editOutput", function(id, value)
        return value .. " {{lastmessage}}"
    end)"#);
    let with_failing = |mut scripts: Value, message: &str| {
        scripts.as_array_mut().unwrap().push(script("manual", &format!("listenEdit('editOutput', function() error('{message}') end)"))[0].take());
        scripts
    };
    for case in ["replay", "pending", "fresh", "changed", "stop", "left", "left-stop"] {
        let second = Arc::new(Notify::new());
        let terminal = Arc::new(Notify::new());
        let mut steps = vec![(stream_line(&json!({"message":{"content":"A"},"done":false})), None)];
        let left = matches!(case, "left" | "left-stop");
        if case == "replay" || left {
            steps.push((stream_line(&json!({"message":{"content":"B"},"done":false})), Some(second.clone())));
        }
        let mut end = Vec::new();
        if case == "pending" {
            // The reader has seen A. This new update still reaches the listener with the same cumulative text.
            end.extend(stream_line(&json!({"message":{"content":""},"done":false})));
        }
        let tail = if case == "fresh" { "B" } else { "" };
        end.extend(stream_line(&json!({"message":{"content":tail},"done":true})));
        steps.push((end, Some(terminal.clone())));
        let server = serve(vec![Reply::Stream(steps)]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"useStreaming":true,"enabledModules":["selected"],"modules":[
                {"id":"selected","name":"Synthetic module","trigger":with_failing(module.clone(), "module boom")}]},
            "messages":[{"role":"user","data":"U","chatId":"question"}],
            "conversation":{"scriptstate":{"$seen":"seed:","$post":"post:"}},
            "character":{"triggerscript":with_failing(script("manual", card), "card boom"),"customscript":[output_rule("MARK$", "RULE")]}
        }));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let raised = notices.clone();
        harness.host = harness.host.clone().with_listener_notices(Arc::new(|_| {}),
            Arc::new(move |notice| raised.lock().unwrap().push(notice)), Arc::new(|_| {}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let before = harness.conversation();
        live.read(Some(0), Duration::from_secs(20), None).await;
        assert_eq!(live.newest().as_deref(), Some("A[] RULE"), "{case}");
        if case == "replay" {
            second.notify_one();
            live.read(Some(1), Duration::from_secs(20), None).await;
            assert_eq!(live.newest().as_deref(), Some("AB[A[] RULE] RULE"));
        }
        if left {
            // The chat is not on screen any more. The listener waits, and the text is kept as it came.
            let (seen, _, _) = live.checkpoint_snapshot().unwrap();
            second.notify_one();
            assert_eq!(unread_text(&live, seen).await, "AB", "{case}");
            assert_eq!(live.newest().as_deref(), Some("A[] RULE"), "{case}");
        }
        assert_eq!(harness.conversation(), before, "{case}");
        if case == "changed" {
            harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(),
                value: with_failing(script("manual", &card.replace("MARK", "UPDATED")), "card boom"),
            }]), ..Default::default() });
        }
        let stopped = matches!(case, "stop" | "left-stop");
        if stopped { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        else { terminal.notify_one(); }
        let execution = finish(task).await;
        assert_eq!(server.requests().len(), 1, "{case}");
        let chat = harness.conversation();
        if stopped {
            assert_eq!(phase(&execution), Phase::Cancelled);
            assert_output_row(&harness, &ticket, &execution, if left { "AB" } else { "A[] RULE" });
            assert_eq!(chat["message"][0], before["message"][0]);
            assert_eq!(chat["scriptstate"], before["scriptstate"]);
            continue;
        }
        assert_eq!(phase(&execution), Phase::Completed, "{case}: {:?}", execution.diagnostic);
        let (input, reply) = match case {
            "pending" => ("A", "A[A[] RULE] RULE"),
            "changed" => ("A", "A[A[] RULE] UPDATED"),
            _ => ("AB", "AB[A[] RULE] RULE"),
        };
        assert_output_row_at(&harness, &ticket, &execution, reply, 2);
        assert_eq!(chat["message"][0]["data"], format!("U{input}"), "{case}");
        let vars = &chat["scriptstate"];
        assert_eq!(vars["$slot"], chat["message"][1]["chatId"], "{case}");
        assert_eq!(vars["$at"], chat["message"][1]["time"].to_string(), "{case}");
        assert_eq!(vars["$seen"], format!("seed:{input}"), "{case}");
        assert_eq!(vars["$post"], format!("post:yes:{reply}"), "{case}");
        // The passes before the last one report nothing.
        let failed = |script: &str, message: &str| RequestListenerNotice::Error {
            message: format!("[string \"...\"]:1: {message}"), script: Some(script.into()) };
        assert_eq!(*notices.lock().unwrap(), [failed("Synthetic character", "card boom"), failed("Synthetic module", "module boom")], "{case}");
    }
}
