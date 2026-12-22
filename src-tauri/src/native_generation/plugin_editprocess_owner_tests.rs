use super::*;
use crate::native_generation::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
use risunest_sync_wire::stamp::DecimalU64;
use std::time::Duration;

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-editprocess.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-editprocess.expected.json");

// A send whose reservation sampled `handlers` `editprocess` handlers.
fn sampled(mut harness: Harness, handlers: u32) -> Harness {
    let mut capture = output_host(false);
    capture.plugins = Some(PluginCapture { settled: true, edit_process: handlers, ..Default::default() });
    harness.intent.host = Some(capture);
    harness
}

fn preparing_with(harness: &Harness, ticket: &Ticket, port: Option<Arc<HostPort>>)
    -> tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>> {
    tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), harness.host.clone(), harness.access.clone(), Arc::default(), None, port))
}

// The next call the port offers, which must be one `editprocess` chain; returns its id and text.
async fn script_call(port: &HostPort, consumer: uuid::Uuid) -> (DecimalU64, String) {
    let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
    let wire = serde_json::to_value(&call).unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("no script call: {wire}") };
    assert_eq!(wire["call"].as_object().unwrap().keys().collect::<Vec<_>>(), ["kind", "mode", "text"]);
    assert_eq!((&wire["call"]["kind"], &wire["call"]["mode"]), (&json!("script"), &json!("editprocess")));
    (id, wire["call"]["text"].as_str().unwrap().to_owned())
}

async fn answer(port: &HostPort, consumer: uuid::Uuid, id: DecimalU64, text: &str) {
    let part = serde_json::from_value(json!({"id": id, "index": 0, "last": true, "text": text})).unwrap();
    port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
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
async fn editprocess_owner_matches_the_typescript_ollama_oracle() {
    use sha2::{Digest, Sha256};
    let oracle: Value = serde_json::from_slice(EXPECTED).unwrap();
    assert_eq!(oracle["generator"], "benchmarks/generation-send/ollama-editprocess-oracle.test.ts");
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
        let server = serve(vec![reply(r#""Synthetic editprocess oracle reply.""#, None)]).await;
        let mut database = expected.get("database").unwrap_or(baseline).clone();
        database["ollamaURL"] = json!(server.origin);
        let mut harness = sampled(setup_database(database), handlers);
        let process_emotions = Arc::new(Mutex::new(Vec::<String>::new()));
        let observed = process_emotions.clone();
        harness.host = harness.host.clone().with_process_emotions(Arc::new(move |names| {
            observed.lock().unwrap().extend(names);
        }));
        let before = harness.messages();
        let ticket = harness.reserve();
        let port = Arc::<HostPort>::default();
        let preparing = preparing_with(&harness, &ticket, Some(port.clone()));
        let consumer = uuid::Uuid::new_v4();
        let entries = expected["entries"].as_array().unwrap();
        assert_eq!(entries.is_empty(), handlers == 0, "{id}");
        // A thrown or non-text chain ends the native preparation, and so does the CBS the decline row's first chain adds.
        let ends = entries.iter().position(|entry| entry.get("thrown").is_some() || !entry["result"].is_string() || id == "decline");
        for entry in &entries[..ends.map_or(entries.len(), |index| index + 1)] {
            let (call, text) = script_call(&port, consumer).await;
            assert_eq!(json!(text), entry["text"], "{id}");
            answer(&port, consumer, call, &chain_answer(entry)).await;
        }
        let result = prepared(preparing).await.unwrap();
        if definition["markScript"] == true {
            assert_eq!(json!(*process_emotions.lock().unwrap()), expected["processEmotions"], "{id}");
        } else {
            assert!(process_emotions.lock().unwrap().is_empty(), "{id}");
        }
        // Each call site crosses the port once, whatever the number of handlers in its chain.
        assert!(matches!(port.exchange(consumer, true, None, None, Duration::ZERO).await.unwrap(), HostExchange::Idle), "{id}");
        let Some(end) = ends else {
            assert_eq!(expected["completed"], true, "{id}");
            let ReadyPreparation::Ready(ready) = result else { panic!("{id}: not ready: {result:?}") };
            let execution = finish(harness.execute(ready)).await;
            let requests = server.requests();
            let actual: Vec<_> = requests.iter().map(|request| std::str::from_utf8(&request.body).unwrap()).collect();
            assert_eq!(json!(actual), expected["requests"], "{id}");
            assert_eq!(phase(&execution), Phase::Completed, "{id}");
            assert_output_row(&harness, &ticket, &execution, expected["reply"].as_str().unwrap());
            // The rule's replacement names a variable write that neither send makes.
            if let Some(scriptstate) = expected.get("scriptstate") { assert_eq!(&harness.conversation()["scriptstate"], scriptstate, "{id}"); }
            continue;
        };
        let ReadyPreparation::Failed { error, status } = result else { panic!("{id}: {result:?}") };
        let entry = &entries[end];
        let (expected_error, recorded) = if let Some(message) = entry.get("thrown") {
            // TS fails the send with the handler's message.
            assert_eq!(&expected["error"], message, "{id}");
            (PreparationError::Plugin { cause: "thrown".into(), message: Some(message.as_str().unwrap().into()) }, PreparationError::PluginFailed("thrown".into()))
        } else if id == "decline" {
            // TS parses `{{screenwidth}}` and finishes this send. Native declines it after the call was served, so it
            // fails without falling back to TS, which would call the handler again.
            assert_eq!(expected["completed"], true, "{id}");
            let declined = PreparationError::Invalid("cbs.screenwidth-after-host".into());
            (declined.clone(), declined)
        } else {
            (PreparationError::Plugin { cause: "result".into(), message: None }, PreparationError::PluginFailed("result".into()))
        };
        assert_eq!((error, status.phase, status.preparation_error), (expected_error, Phase::Failed, Some(recorded)), "{id}");
        assert!(server.requests().is_empty(), "{id}");
        assert_eq!(harness.messages(), before, "{id}");
    }
}

#[tokio::test]
async fn editprocess_repeat_back_uses_the_greeting_and_trigger_edits_after_the_plugin() {
    let server = serve(vec![reply(r#""Reply.""#, None)]).await;
    let mut window: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-owner-window-response.json")).unwrap();
    let rows = window["messages"].as_array_mut().unwrap();
    rows[0]["role"] = json!("char");
    rows[0]["data"] = json!("[hidden]");
    rows[2]["data"] = json!("Seed [draft]");
    rows.push(json!({"role":"char","data":"Answer.","chatId":"answer"}));
    let mut harness = sampled(output_harness(&server.origin, &json!({
        "messages":rows, "conversation":{"fmIndex":null},
        "character":{"firstMsgIndex":0, "alternateGreetings":["Welcome [alternate]"],
            "triggerscript":[{"comment":"","type":"start","conditions":[],
                "effect":[{"type":"modifychat","index":"2","value":"Seed [edited]"}]}],
            "customscript":[{"type":"editprocess","in":"\\[[a-z]+\\]","out":"@@repeat_back end_nl"}]}
    })), 1);
    harness.intent.history_window = Some(crate::native_generation::inputs::HistoryWindowRequest { multiplier: 1.0 });
    let ticket = harness.reserve();
    let port = Arc::<HostPort>::default();
    let preparing = preparing_with(&harness, &ticket, Some(port.clone()));
    let consumer = uuid::Uuid::new_v4();
    for (input, output) in [("Seed [edited]", "Seed"), ("Ordinary question.", "Question."), ("Answer.", "Hooked.")] {
        let (id, text) = script_call(&port, consumer).await;
        assert_eq!(text, input);
        answer(&port, consumer, id, &json!({"ok":true,"value":output}).to_string()).await;
    }
    let result = prepared(preparing).await.unwrap();
    let ReadyPreparation::Ready(ready) = result else { panic!("not ready: {result:?}") };
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let sent: Vec<_> = body["messages"].as_array().unwrap().iter().filter(|row| row["role"] != "system").collect();
    // The previous character row contributes its stored edit, not the text transformed for the prompt.
    assert_eq!(json!(sent), json!([
        {"role":"assistant","content":"Seed\n[alternate]"},
        {"role":"user","content":"Question."},
        {"role":"assistant","content":"Hooked.\n[edited]"}
    ]));
    rows[2]["data"] = json!("Seed [edited]");
    assert_eq!(&harness.messages()[..rows.len()], rows.as_slice());
    assert_output_row(&harness, &ticket, &execution, "Reply.");
}

// Without a port, a send that reaches a plugin call fails as when the WebView that would run it is gone.
#[tokio::test]
async fn an_editprocess_call_without_a_port_fails_as_a_lost_document() {
    let server = serve(Vec::new()).await;
    let mut harness = sampled(setup(&server.origin, json!({}), None), 1);
    let ticket = harness.reserve();
    let ReadyPreparation::Failed { error, status } = prepared(preparing_with(&harness, &ticket, None)).await.unwrap() else { panic!("not failed") };
    assert_eq!(error, PreparationError::Plugin { cause: "lost".into(), message: Some("Plugin sandbox terminated".into()) });
    assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(PreparationError::PluginFailed("lost".into()))));
    assert!(server.requests().is_empty());
}

// A hard cancellation ends the wait: the WebView is told the call is cancelled and the preparation settles cancelled.
#[tokio::test]
async fn a_hard_cancellation_ends_a_pending_editprocess_call() {
    let server = serve(Vec::new()).await;
    let mut harness = sampled(setup(&server.origin, json!({}), None), 1);
    let before = harness.messages();
    let ticket = harness.reserve();
    let port = Arc::<HostPort>::default();
    let preparing = preparing_with(&harness, &ticket, Some(port.clone()));
    let consumer = uuid::Uuid::new_v4();
    let (call, _) = script_call(&port, consumer).await;
    service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Edit).unwrap();
    let ReadyPreparation::Existing(status) = prepared(preparing).await.unwrap() else { panic!("a cancelled preparation produced a send") };
    assert_eq!((status.phase, status.preparation_error), (Phase::Cancelled, None));
    assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::Edit));
    let seen = port.exchange(consumer, true, Some(call), None, Duration::from_secs(20)).await.unwrap();
    assert!(matches!(seen, HostExchange::Cancelled { .. } | HostExchange::Closed), "{seen:?}");
    assert!(server.requests().is_empty());
    assert_eq!(harness.messages(), before);
}
