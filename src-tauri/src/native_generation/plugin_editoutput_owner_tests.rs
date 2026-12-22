use super::*;
use crate::native_generation::{cbs::PluginCapture, host_port::{HostExchange, HostPort}, inputs::SendMode};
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
async fn next_call(port: &HostPort, consumer: uuid::Uuid, delivered: &mut Option<HostExchange>) -> (DecimalU64, Value) {
    let call = match delivered.take() {
        Some(call) => call,
        None => port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap(),
    };
    let wire = serde_json::to_value(&call).unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("no plugin call: {wire}") };
    (id, wire["call"].clone())
}

// Answers the held call and keeps a call the same exchange delivered.
async fn answer(port: &HostPort, consumer: uuid::Uuid, id: DecimalU64, text: &str) -> Option<HostExchange> {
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
        let rows = harness.messages();
        let output = harness.evidence(&ticket).output;
        // Lose each write's acknowledgement after SQLite commits. The final row has the same text but now owns variants.
        harness.faults(vec![Some(Fault::LoseReply)]);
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
            let OutputState::Committed(receipt) = output else { panic!("missing first choice receipt") };
            assert_eq!(receipt.source_sequence, 1);
            first_revision = Some(receipt.receipt_revision);
        }
    }
    let execution = finish(task).await;
    let receipt = execution.output.as_ref().expect("missing completed choice receipt");
    assert_eq!(receipt.source_sequence, 2);
    assert_eq!(receipt.receipt_revision, first_revision.unwrap() + 1);
    assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt.clone()));
    execution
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
                "igpPrompt":"<|im_start|>user\nReply: {{lastmessage}}<|im_end|>"},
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
        assert_eq!(body["messages"], json!([{"role":"user","content":"Reply: Final."}]));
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
                tokio::spawn(async move { reader.read(Some(have), Duration::from_secs(20)).await })
            });
            if let Some(live) = &live {
                if read.is_some() { live.wait_for_reader(u64::try_from(index).unwrap() + 1).await; }
                gates[index].notify_one();
            }
            let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
            assert_eq!(call, json!({"kind": "script", "mode": "editoutput", "text": entry["text"]}), "{id}");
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
        // Native keeps CBS it cannot evaluate in the stored row where TS evaluates it (accepted `reply-cbs-deferred`), and
        // keeps the last processed text when a streamed chain fails where TS stores that snapshot unprocessed (accepted
        // `stream-processing-fallback`).
        let written = match id {
            "deferred-cbs" => json!([entries[0]["result"]]),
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
    // The provider stays silent past the display interval before anything reads the reply.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let consumer = uuid::Uuid::new_v4();
    assert!(matches!(port.exchange(consumer, true, None, None, Duration::ZERO).await.unwrap(), HostExchange::Idle));
    let reader = live.clone();
    let read = tokio::spawn(async move { reader.read(Some(0), Duration::from_secs(20)).await });
    let mut delivered = None;
    let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
    assert_eq!(call["text"], "Synthetic");
    delivered = answer(&port, consumer, call_id, r#"{"ok":true,"value":"Synthetic [edited]"}"#).await;
    tokio::time::timeout(Duration::from_secs(20), read).await.unwrap().unwrap();
    assert_eq!(live.newest().as_deref(), Some("Synthetic [edited]\n[visible]"));
    terminal.notify_one();
    let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
    assert_eq!(call["text"], "Synthetic reply.");
    assert!(answer(&port, consumer, call_id, r#"{"ok":true,"value":"Synthetic reply. [edited]"}"#).await.is_none());
    let execution = finish(owner).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(server.requests().len(), 1);
    assert_output_row(&harness, &ticket, &execution, "Synthetic reply. [edited]\n[visible]");
}
