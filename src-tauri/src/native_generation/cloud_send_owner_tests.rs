//! Ollama Cloud in `ollamaRequestFormat` 2 (Anthropic Messages) and 0 (OpenAI-compatible chat) against the real TS Send
//! capture (`cloud-send` in the Anthropic Send fixtures). The request goes to the loopback origin in place of ollama.com.
//! The named difference `cloud-anthropic-key`: for an empty Ollama key TypeScript sends the Claude key to ollama.com in the
//! Messages format. Native never sends it and sends what TypeScript sends when both keys are empty.

use super::{
    assert_buffered_output, assert_labeled_output_row, buffered_oracle, buffered_oracle_database, finish,
    loopback::{serve, Reply, Request}, owner, phase, setup_database, wait_for_live_text, Phase, RegistryLimits,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/cloud-send.cases.json");
const CAPTURE: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/cloud-send.expected.json");
pub(super) const KEY: &str = "synthetic-native-ollama-cloud-key";
const CLAUDE_KEY: &str = "synthetic-native-claude-key";

/// The stored records of a capture with the synthetic keys in place of the redacted ones.
fn database(first: &Value, result: &Value, origin: &str, id: &str) -> Value {
    let mut database = buffered_oracle_database(first, result, origin);
    for (field, key) in [("ollamaApiKey", KEY), ("claudeAPIKey", CLAUDE_KEY)] {
        assert_eq!(database[field], "<redacted>", "{id}: {field}");
        database[field] = json!(key);
    }
    database
}

pub(super) fn cloud_wire(request: &Request, captured: &Value, id: &str) {
    assert_eq!(Some(request.method.as_str()), captured["method"].as_str(), "{id}");
    assert_eq!(Some(request.path.as_str()), captured["wire"]["path"].as_str(), "{id}");
    assert_eq!(request.body, captured["body"].as_str().unwrap().as_bytes(), "{id}");
    let captured_headers = captured["wire"]["headers"].as_array().unwrap();
    assert!(captured_headers.iter().any(|pair| pair[0] == "authorization"), "{id}");
    for pair in captured_headers {
        let name = pair[0].as_str().unwrap();
        // The capture redacts its synthetic Ollama key; this side sends its own.
        let expected = match pair[1].as_str() {
            Some("<redacted>") if name == "authorization" => Some(format!("Bearer {KEY}")),
            value => value.map(str::to_owned),
        };
        assert_eq!(request.header(name), expected.as_deref(), "{id}: {name}");
    }
    assert_eq!(request.header("x-api-key"), None, "{id}");
}

/// Whether the case stores both keys empty.
fn empty_keys(definition: &Value) -> bool { definition["ollamaKey"] == "empty" }

#[tokio::test]
async fn buffered_cloud_sends_match_the_typescript_send_oracle() {
    let (definitions, oracle) = buffered_oracle(CASES, CAPTURE);
    let first = &oracle["cases"][0]["result"];
    let ids: Vec<&str> = oracle["cases"].as_array().unwrap().iter().map(|record| record["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["cloud-messages", "cloud-chat", "cloud-messages-empty-keys", "cloud-chat-empty-keys",
        "cloud-messages-stored-tool-calls", "cloud-chat-stored-tool-calls"]);
    let cases = definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap());
    for (definition, record) in cases.filter(|(definition, _)| !empty_keys(definition)) {
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let reply = definition["replies"][0].get("body").cloned()
            .unwrap_or_else(|| json!({"content":[{"type":"text","text":"Synthetic reply."}]}));
        let server = serve(vec![Reply::Respond { status: "200 OK", body: reply.to_string().into_bytes() }]).await;
        let mut harness = setup_database(database(first, result, &server.origin, id));
        let mut ready = harness.ready().await;
        assert!(server.requests().is_empty(), "{id}: probing or preparing sent a request");
        ready.set_cloud_test_origin(&server.origin);
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        cloud_wire(&requests[0], &result["requests"]["tape"][0], id);
        assert_buffered_output(&harness, &execution, &result["stored"]["outputs"][0], id);
        assert_eq!(harness.messages().len() as u64, result["stored"]["messageCount"].as_u64().unwrap(), "{id}");
    }
}

#[tokio::test]
async fn an_empty_ollama_key_sends_the_typescript_request_for_both_keys_empty_and_never_the_claude_key() {
    let (definitions, oracle) = buffered_oracle(CASES, CAPTURE);
    let first = &oracle["cases"][0]["result"];
    let mut sent = Vec::new();
    let cases = definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap());
    for (definition, record) in cases.filter(|(definition, _)| empty_keys(definition)) {
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let reply = definition["replies"][0].get("body").cloned()
            .unwrap_or_else(|| json!({"content":[{"type":"text","text":"Synthetic reply."}]}));
        let server = serve(vec![Reply::Respond { status: "200 OK", body: reply.to_string().into_bytes() }]).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        for field in ["ollamaApiKey", "claudeAPIKey"] { assert_eq!(database[field], "", "{id}: TypeScript sent with {field} empty"); }
        database["claudeAPIKey"] = json!(CLAUDE_KEY);
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        ready.set_cloud_test_origin(&server.origin);
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        let request = &requests[0];
        cloud_wire(request, &result["requests"]["tape"][0], id);
        let wire = format!("{} {:?} {}", request.path, request.headers, String::from_utf8_lossy(&request.body));
        assert!(!wire.contains(CLAUDE_KEY), "{id}: the Claude key reached the request");
        assert_buffered_output(&harness, &execution, &result["stored"]["outputs"][0], id);
        assert_eq!(harness.messages().len() as u64, result["stored"]["messageCount"].as_u64().unwrap(), "{id}");
        sent.push(id);
    }
    assert_eq!(sent, ["cloud-messages-empty-keys", "cloud-chat-empty-keys"]);
}

#[tokio::test]
async fn streamed_cloud_messages_send_matches_the_typescript_request_and_label() {
    let (_, oracle) = buffered_oracle(CASES, CAPTURE);
    let record = &oracle["cases"][0];
    assert_eq!(record["id"], "cloud-messages");
    let result = &record["result"];
    let frame = |text: &str| format!("data: {}\n\n", json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}})).into_bytes();
    let release = Arc::new(Notify::new());
    let server = serve(vec![Reply::EventStream { content_type: None,
        steps: vec![(frame("Visible"), None), (frame(" reply."), Some(release.clone()))], interrupted: false }]).await;
    let mut database = database(result, result, &server.origin, "streamed");
    database["useStreaming"] = json!(true);
    let mut harness = setup_database(database);
    let ticket = harness.reserve();
    let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    ready.set_cloud_test_origin(&server.origin);
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).expect("stream reserved");
    assert_eq!(&*wait_for_live_text(&live, |text| text == "Visible").await, "Visible");
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let model = result["stored"]["outputs"][0]["generationInfo"]["model"].as_str().unwrap();
    assert_labeled_output_row(&harness, &ticket, &execution, "Visible reply.", model);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let mut expected = result["requests"]["tape"][0].clone();
    let body = expected["body"].as_str().unwrap().replace("\"stream\":false", "\"stream\":true");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["stream"], true);
    expected["body"] = json!(body);
    cloud_wire(&requests[0], &expected, "streamed");
}
