use super::*;
use crate::native_generation::{cbs::PluginCapture, host_port::{HostExchange, HostPort}, inputs::SendMode};
use risunest_sync_wire::stamp::DecimalU64;
use std::time::Duration;

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-editoutput.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-editoutput.expected.json");

// A send whose reservation sampled `handlers` `editoutput` handlers and `after_request` afterRequest replacers.
fn sampled(mut harness: Harness, handlers: u32, after_request: u32) -> Harness {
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
        let server = serve(vec![reply(r#""  Synthetic editoutput oracle reply.  ""#, None)]).await;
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
        for entry in entries {
            let (call_id, call) = next_call(&port, consumer, &mut delivered).await;
            assert_eq!(call, json!({"kind": "script", "mode": "editoutput", "text": entry["text"]}), "{id}");
            assert_eq!(server.requests().len(), 1, "{id}");
            assert_eq!(harness.messages(), before, "{id}: output was committed before its handlers ran");
            if id == "stop" {
                // The handler stops the send while it runs.
                assert_eq!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live);
                let seen = port.exchange(consumer, true, Some(call_id), None, Duration::from_secs(20)).await.unwrap();
                assert!(matches!(seen, HostExchange::Cancelled { .. } | HostExchange::Closed), "{id}: {seen:?}");
                break;
            }
            delivered = answer(&port, consumer, call_id, &chain_answer(entry)).await;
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
        assert_eq!(json!(rows[start..].iter().map(|row| &row["data"]).collect::<Vec<_>>()), expected["written"], "{id}");
        if expected["completed"] == true {
            assert_eq!(phase(&execution), Phase::Completed, "{id}");
            assert!(execution.diagnostic.is_none(), "{id}");
            if !continuing { assert_output_row(&harness, &ticket, &execution, expected["written"][0].as_str().unwrap()); }
            continue;
        }
        if id == "stop" {
            assert_eq!(phase(&execution), Phase::Cancelled, "{id}");
            assert!(execution.output.is_none() && execution.diagnostic.is_none(), "{id}");
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User), "{id}");
            continue;
        }
        assert_eq!(phase(&execution), Phase::Failed, "{id}");
        let receipt = execution.output.as_ref().expect("the stored fallback row has an output receipt");
        assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt.clone()), "{id}");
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
