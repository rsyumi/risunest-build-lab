use super::{anthropic_wire, assert_buffered_output, buffered_oracle, buffered_oracle_database, cloud_send, finish, serve, setup_database, Reply};
use crate::native_generation::{
    anthropic_keepalive::tests::{Driven, REGISTERED_AT, TICK_MS},
    anthropic_transport::tests::{completion, KEY, PROXY_KEY},
};
use serde_json::{json, Value};

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/keepalive.cases.json");
const CAPTURE: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/keepalive.expected.json");

// With retrieval caching on, the Send stores the reply TypeScript stores, and the 20-second ticks on a driven clock send
// the keep-alive requests the WebView observer sends, on the same ticks. Ollama Cloud in the Messages format registers too.
#[tokio::test]
async fn retrieval_caching_send_and_its_keep_alives_match_the_typescript_oracle() {
    let (definitions, oracle) = buffered_oracle(CASES, CAPTURE);
    let first = &oracle["cases"][0]["result"];
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        assert_eq!(definition["id"], record["id"]);
        let id = record["id"].as_str().unwrap();
        let proxy = definition["preset"]["aiModel"] == "reverse_proxy";
        let cloud = definition["preset"]["aiModel"] == "ollama-cloud";
        let result = &record["result"];
        let expected = &result["keepAlive"];
        let keep_alives: u64 = expected["fires"].as_array().unwrap().iter().map(|fire| fire["requests"].as_u64().unwrap()).sum();
        let server = serve((0..=keep_alives).map(|_| {
            Reply::Respond { status: "200 OK", body: completion("Synthetic reply.").to_string().into_bytes() }
        }).collect()).await;

        let mut database = buffered_oracle_database(first, result, &server.origin);
        assert_eq!(database["claudeRetrivalCaching"], true, "{id}");
        database["aiModel"] = json!("ollama-hosted");
        database["customAPIFormat"] = json!(0);
        if database["claudeAPIKey"] == "<redacted>" { database["claudeAPIKey"] = json!(KEY); }
        if cloud {
            assert_eq!(database["ollamaApiKey"], "<redacted>", "{id}");
            database["ollamaApiKey"] = json!(cloud_send::KEY);
        }
        if proxy {
            assert_eq!(database["botPresets"][0]["proxyKey"], "<redacted>");
            database["botPresets"][0]["proxyKey"] = json!(PROXY_KEY);
        }
        let key = if proxy { PROXY_KEY } else { KEY };
        let driven = Driven::new(&server.origin, REGISTERED_AT);
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        if cloud { ready.set_cloud_test_origin(&server.origin); } else if !proxy { ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin)); }
        let wire = |request: &super::loopback::Request, captured: &Value, id: &str| if cloud { cloud_send::cloud_wire(request, captured, id) } else { anthropic_wire(request, captured, key, id) };
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        wire(&requests[0], &result["requests"]["tape"][0], id);
        assert_buffered_output(&harness, &execution, &result["stored"]["outputs"][0], id);
        assert_eq!(harness.messages().len() as u64, result["stored"]["messageCount"].as_u64().unwrap(), "{id}");
        assert!(driven.holds_request(), "{id}: the send kept no request");

        let mut fires = Vec::new();
        for tick in 1..=definition["keepAliveTicks"].as_i64().unwrap() {
            let (before, fired) = (server.requests().len(), driven.fires());
            driven.tick_at(REGISTERED_AT + tick * TICK_MS).await;
            if driven.fires() > fired {
                driven.fires_ended(driven.fires()).await;
                fires.push(json!({"tick": tick, "requests": server.requests().len() - before}));
            }
        }
        assert_eq!(Value::Array(fires), expected["fires"], "{id}");
        let tape = expected["tape"].as_array().unwrap();
        let sent = server.requests();
        assert_eq!(sent.len() as u64, 1 + keep_alives, "{id}");
        for (index, request) in sent[1..].iter().enumerate() {
            wire(request, tape.get(index).filter(|_| tape.len() > 1).unwrap_or(&tape[0]), id);
        }
    }
}
