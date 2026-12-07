use super::{buffered_oracle, buffered_oracle_database, finish, output_host, phase, serve, setup_database, Phase, ReadyOllama, Reply};
use super::super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
use serde::Deserialize;
use serde_json::{json, value::RawValue, Value};
use std::{sync::Arc, time::Duration};

#[derive(Deserialize)]
struct Offer<'a> { #[serde(borrow)] call: OfferedCall<'a> }
#[derive(Deserialize)]
struct OfferedCall<'a> { kind: String, label: String, #[serde(borrow)] body: &'a RawValue }

fn served(reply: &Value) -> Reply {
    let body = reply["body"].as_str().unwrap().as_bytes().to_vec();
    match (reply["status"].as_u64().unwrap(), reply["contentType"].as_str().unwrap()) {
        (200, "application/json") => Reply::Respond { status: "200 OK", body },
        (429, "application/json") => Reply::Respond { status: "429 Too Many Requests", body },
        (200, "text/event-stream") => Reply::EventStream { content_type: Some("text/event-stream"), steps: vec![(body, None)], interrupted: false },
        (200, "application/x-ndjson") => Reply::Stream(vec![(body, None)]),
        other => panic!("unexpected body interceptor oracle reply {other:?}"),
    }
}

/// Replays each TS Send with its synthetic interceptors: every round the native owner offers carries the label and body
/// TS handed its first interceptor, the recorded pump answer goes back, and the provider receives the bytes TS sent.
async fn replay(definitions: &[u8], expected: &[u8], generator: &str, key: &str, target: impl Fn(&mut ReadyOllama, &str)) {
    let (definitions, oracle) = buffered_oracle(definitions, expected);
    assert_eq!(oracle["generator"], generator);
    let recordings = oracle["cases"].as_array().unwrap();
    let first = &recordings[0]["result"];
    for (definition, recording) in definitions["cases"].as_array().unwrap().iter().zip(recordings) {
        assert_eq!(definition["id"], recording["id"]);
        let id = definition["id"].as_str().unwrap();
        let result = &recording["result"];
        let server = serve(result["replies"].as_array().unwrap().iter().map(served).collect()).await;
        let mut harness = setup_database(buffered_oracle_database(first, result, &server.origin));
        let chain = definition["chain"].as_array().map_or(4, Vec::len);
        let mut capture = output_host(false);
        capture.plugins = Some(PluginCapture { settled: true, body_intercepters: u32::try_from(chain).unwrap(), ..Default::default() });
        harness.intent.host = Some(capture);
        let before = harness.messages();
        let mut ready = harness.ready().await;
        // A case that names its own request URL keeps it.
        if definition["preset"]["forceReplaceUrl"].is_null() { target(&mut ready, &server.origin); }
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let mut owner = Some(harness.execute(ready));
        let consumer = uuid::Uuid::new_v4();
        let rounds = result["rounds"].as_array().unwrap();
        // A request refused before the interceptors settles without offering a round.
        let settled = if rounds.is_empty() { Some(finish(owner.take().unwrap()).await) } else { None };
        let wait = if settled.is_some() { Duration::ZERO } else { Duration::from_secs(20) };
        let mut next = port.exchange(consumer, true, None, None, wait).await.unwrap();
        for (index, round) in rounds.iter().enumerate() {
            let text = serde_json::to_string(&next).unwrap();
            let HostExchange::Call { id: call_id, .. } = next else { panic!("{id}: no round {index}: {text}"); };
            let offer: Offer = serde_json::from_str(&text).unwrap();
            assert_eq!(offer.call.kind, "bodyIntercepter", "{id}");
            assert_eq!(offer.call.label, round["label"].as_str().unwrap(), "{id}: round {index}");
            let body = if round["form"] == "text" { serde_json::from_str::<String>(offer.call.body.get()).unwrap() } else { offer.call.body.get().to_owned() };
            assert_eq!(body, round["body"].as_str().unwrap(), "{id}: round {index}");
            assert!(!text.contains(key), "{id}: round {index} carries the credential");
            let answer = serde_json::from_value(json!({ "id": call_id, "index": 0, "last": true, "text": round["answer"] })).unwrap();
            next = port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap();
            if matches!(next, HostExchange::Idle) && index + 1 < rounds.len() {
                next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            }
        }
        assert!(matches!(next, HostExchange::Idle), "{id}: {next:?}");
        let execution = match owner { Some(owner) => finish(owner).await, None => settled.unwrap() };
        let requests = server.requests();
        let expected_requests = result["requests"].as_array().unwrap();
        let bodies: Vec<_> = requests.iter().map(|request| std::str::from_utf8(&request.body).unwrap()).collect();
        let expected_bodies: Vec<_> = expected_requests.iter().map(|request| request["body"].as_str().unwrap()).collect();
        assert_eq!(bodies, expected_bodies, "{id}");
        for (request, expected) in requests.iter().zip(expected_requests) {
            assert_eq!(request.method, expected["method"].as_str().unwrap(), "{id}");
            assert_eq!(request.path.split('?').next(), expected["path"].as_str(), "{id}");
        }
        let rows = harness.messages();
        assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
        if let Some(text) = result["output"].as_str() {
            assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
            assert_eq!(rows.len(), before.len() + 1, "{id}");
            assert_eq!(rows.last().unwrap()["data"], text, "{id}");
        } else {
            assert_eq!(phase(&execution), Phase::Failed, "{id}: {execution:?}");
            assert_eq!(rows.len(), before.len(), "{id}");
        }
        // A Send that threw returned nothing; the native owner fails it like any other.
        let returned = if result["thrown"] == true { Value::Null } else { json!(result["output"].is_string()) };
        assert_eq!(result["returned"], returned, "{id}");
        assert!(!format!("{execution:?}").contains(key), "{id}");
    }
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_openai_chat_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/openai-chat.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/openai-chat.expected.json"),
        "benchmarks/generation-send/openai-oracle.test.ts", "sk-synthetic-openai-direct-oracle-43a2",
        |ready, origin| ready.set_openai_direct_test_url(format!("{origin}/v1/chat/completions"))).await;
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_openai_responses_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/openai-responses.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/openai-responses.expected.json"),
        "benchmarks/generation-send/openai-responses-send.oracle.test.ts", "sk-synthetic-stock-responses-821c",
        |ready, origin| ready.set_openai_direct_test_url(format!("{origin}/v1/responses"))).await;
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_anthropic_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/anthropic.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/anthropic.expected.json"),
        "benchmarks/generation-send/anthropic-oracle.test.ts", "synthetic-an3-key-claude",
        |ready, origin| ready.set_anthropic_test_url(format!("{origin}/v1/messages"))).await;
}

#[tokio::test]
async fn body_intercepters_and_metadata_match_the_typescript_gemini_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/gemini.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/gemini.expected.json"),
        "benchmarks/generation-send/gemini-send.oracle.test.ts", "synthetic-gemini-key-4c82",
        |ready, origin| ready.set_gemini_test_origin(origin)).await;
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_ollama_cloud_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/ollama-cloud.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/ollama-cloud.expected.json"),
        "benchmarks/generation-send/ollama-cloud-body-intercepters.oracle.test.ts", "synthetic-body-intercepter-ollama-key-4e08",
        |ready, origin| ready.set_cloud_test_origin(origin)).await;
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_mistral_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/mistral.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/mistral.expected.json"),
        "benchmarks/generation-send/mistral-send.oracle.test.ts", "synthetic-direct-mistral-key-5b21",
        |ready, origin| ready.set_mistral_test_origin(origin)).await;
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_ollama_cloud_messages_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/ollama-cloud-messages.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/ollama-cloud-messages.expected.json"),
        "benchmarks/generation-send/ollama-cloud-body-intercepters.oracle.test.ts", "synthetic-body-intercepter-ollama-messages-key-7a51",
        |ready, origin| ready.set_cloud_test_origin(origin)).await;
}

#[tokio::test]
async fn body_intercepters_match_the_typescript_ollama_cloud_chat_oracle() {
    replay(include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/ollama-cloud-chat.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/body-intercepters/ollama-cloud-chat.expected.json"),
        "benchmarks/generation-send/ollama-cloud-body-intercepters.oracle.test.ts", "synthetic-body-intercepter-ollama-chat-key-2c96",
        |ready, origin| ready.set_cloud_test_origin(origin)).await;
}
