use super::{
    finish, journal, loopback,
    openai_send_oracle_support::{assert_reopened_send, assert_request},
    phase, service, setup_database, text_fixture, Harness, OwnerExecution, Phase, ReadyPreparation, Reply,
};
use serde_json::{json, Value};

const KEY: &str = "synthetic-direct-mistral-key-0c9d";
const PROXY_KEY: &str = "synthetic-mistral-proxy-key-9e14";

fn mistral_harness(preset: Value, root: Value) -> Harness {
    let fixture = text_fixture();
    let mut database = fixture["root"].clone();
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = fixture["messages"].clone();
    let mut character = fixture["character"].clone();
    character["chats"] = json!([conversation]);
    database["characters"] = json!([character]);
    let mut record = fixture["preset"].clone();
    for (key, value) in preset.as_object().unwrap() { record[key] = value.clone(); }
    database["botPresets"] = json!([record]);
    setup_database(database)
}

fn reply(status: u64, body: &str) -> Reply {
    let status = match status { 200 => "200 OK", 400 => "400 Bad Request", other => panic!("unexpected Mistral reply status {other}") };
    Reply::Respond { status, body: body.as_bytes().to_vec() }
}

fn answer(text: &str) -> Reply {
    reply(200, &json!({"choices":[{"index":0,"message":{"role":"assistant","content":text}}]}).to_string())
}

async fn send(harness: &mut Harness, origin: Option<&str>) -> OwnerExecution {
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
    let mut ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("preparation did not become ready: {other:?}"),
    };
    if let Some(origin) = origin { ready.set_mistral_test_origin(origin); }
    finish(harness.execute(ready)).await
}

#[tokio::test]
async fn direct_mistral_sends_one_buffered_request_with_streaming_on() {
    let mut harness = mistral_harness(json!({"aiModel":"mistral-large-latest"}), json!({"mistralKey":KEY,"useStreaming":true}));
    let before = harness.messages();
    let server = loopback::serve(vec![answer("Synthetic Mistral reply.")]).await;
    let execution = send(&mut harness, Some(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/v1/chat/completions"));
    assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {KEY}").as_str()));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!((&body["model"], &body["safe_prompt"], &body["max_tokens"]), (&json!("mistral-large-latest"), &json!(false), &json!(64)));
    assert!(body.get("stream").is_none(), "{body}");
    let rows = harness.messages();
    assert_eq!(rows[..before.len()], before[..]);
    assert_eq!(rows.len(), before.len() + 1);
    assert_eq!((&rows[before.len()]["data"], &rows[before.len()]["generationInfo"]["model"]),
        (&json!("Synthetic Mistral reply."), &json!("mistral-large-latest")));
    assert!(!journal(&harness.store).contains(KEY));
}

#[tokio::test]
async fn custom_api_mistral_retries_a_failed_reply_and_records_the_custom_label() {
    let server = loopback::serve(vec![reply(400, r#"{"error":{"message":"Synthetic overload."}}"#), answer("Synthetic proxy reply.")]).await;
    let mut harness = mistral_harness(json!({"aiModel":"reverse_proxy","customAPIFormat":4,
        "forceReplaceUrl":format!("{}/v1/chat/completions", server.origin),"proxyKey":PROXY_KEY,"customProxyRequestModel":"synthetic-proxy-model"}),
        json!({"mistralKey":KEY,"requestRetrys":1,"customTokenizer":"mistral"}));
    let execution = send(&mut harness, None).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.header("authorization"), Some(format!("Bearer {PROXY_KEY}").as_str()));
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], "reverse_proxy");
    }
    let row = harness.messages().pop().unwrap();
    assert_eq!((&row["data"], &row["generationInfo"]["model"]), (&json!("Synthetic proxy reply."), &json!("custom-synthetic-proxy-model")));
}

#[tokio::test]
async fn a_mistral_reply_reports_why_it_ended() {
    let mut harness = mistral_harness(json!({"aiModel":"mistral-large-latest"}), json!({"mistralKey":KEY}));
    let choice = json!({"index":0,"message":{"role":"assistant","content":"Cut."},"finish_reason":"length"});
    let server = loopback::serve(vec![reply(200, &json!({"choices":[choice]}).to_string())]).await;
    let mut ready = harness.ready().await;
    ready.set_mistral_test_origin(&server.origin);
    assert_eq!(ready.first_finish_reasons().await, [Some("length".to_owned())]);
}

#[tokio::test]
async fn a_failed_mistral_reply_carries_the_http_error_prefix() {
    let mut harness = mistral_harness(json!({"aiModel":"open-mistral-nemo"}), json!({"mistralKey":KEY}));
    let before = harness.messages();
    let server = loopback::serve(vec![reply(400, r#"{"error":{"message":"Synthetic invalid request."}}"#)]).await;
    let execution = send(&mut harness, Some(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 1);
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status, diagnostic.prefix), ("http", Some(400), Some("httpError")));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), "Synthetic invalid request.");
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
}

fn replay_reply(reply_value: &Value) -> Reply {
    assert_eq!(reply_value["contentType"], "application/json");
    reply(reply_value["status"].as_u64().unwrap(), reply_value["body"].as_str().unwrap())
}

#[tokio::test]
#[ignore = "requires the fresh Mistral TypeScript Send capture"]
async fn live_mistral_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_MISTRAL_SEND_ORACLE").expect("fresh Mistral Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["small-buffered", "large-streaming-on", "custom-api-mistral", "nemo-http-error"]);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = if db["preset"]["aiModel"] == "reverse_proxy" { &db["preset"]["proxyKey"] } else { &db["root"]["mistralKey"] };
        let key = key.as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = json!([db["preset"]]);
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let expected_requests = case["requests"].as_array().unwrap();
        let server = loopback::serve(expected_requests.iter().map(|request| replay_reply(&request["reply"])).collect()).await;
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
            .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };
        ready.set_mistral_test_origin(&server.origin);
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected_requests.len(), "{id}: {execution:?}");
        for (request, expected) in requests.iter().zip(expected_requests) {
            let origin = reqwest::Url::parse(expected["url"].as_str().unwrap()).unwrap().origin().ascii_serialization();
            assert_request(request, expected, &origin, id);
        }
        if case["output"].is_null() {
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert!(execution.output.is_none(), "{id}");
            assert_eq!(harness.messages(), before, "{id}");
            let alerts = case["alerts"].as_array().unwrap();
            assert_eq!(alerts.len(), 1, "{id}");
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            assert_eq!(diagnostic.prefix, Some("httpError"), "{id}");
            assert_eq!(diagnostic.failure.http_status, Some(400), "{id}");
            let shown = case["httpErrorPrefix"].as_str().unwrap().to_owned() + &String::from_utf16_lossy(diagnostic.message.as_ref().unwrap());
            assert_eq!(shown, alerts[0]["msg"].as_str().unwrap(), "{id}");
            assert!(!journal(&harness.store).contains(key), "{id}");
            assert!(!format!("{execution:?}").contains(key), "{id}");
        } else {
            assert_reopened_send(&harness, &ticket, &execution, case, key);
        }
    }
}
