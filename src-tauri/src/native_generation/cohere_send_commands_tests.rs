use super::{
    finish, journal, loopback,
    openai_send_oracle_support::{assert_reopened_send, assert_request},
    phase, service, setup_database, text_fixture, Harness, OwnerExecution, Phase, ReadyPreparation, Reply,
};
use serde_json::{json, Value};

const KEY: &str = "synthetic-direct-cohere-key-5b21";
const PROXY_KEY: &str = "synthetic-cohere-proxy-key-81fa";
const NO_USER_MESSAGE: &str = "Cohere requires a user message to generate a response";

fn cohere_harness(preset: Value, root: Value, messages: Option<Value>) -> Harness {
    let fixture = text_fixture();
    let mut database = fixture["root"].clone();
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = messages.unwrap_or_else(|| fixture["messages"].clone());
    let mut character = fixture["character"].clone();
    character["chats"] = json!([conversation]);
    database["characters"] = json!([character]);
    let mut record = fixture["preset"].clone();
    for (key, value) in preset.as_object().unwrap() { record[key] = value.clone(); }
    database["botPresets"] = json!([record]);
    setup_database(database)
}

fn reply(status: u64, body: &str) -> Reply {
    let status = match status { 200 => "200 OK", 400 => "400 Bad Request", other => panic!("unexpected Cohere reply status {other}") };
    Reply::Respond { status, body: body.as_bytes().to_vec() }
}

fn answer(text: &str) -> Reply {
    reply(200, &json!({"response_id":"synthetic-response","text":text,"generation_id":"synthetic-generation","finish_reason":"COMPLETE"}).to_string())
}

fn custom_api_preset(origin: &str) -> Value {
    json!({"aiModel":"reverse_proxy","customAPIFormat":8,"forceReplaceUrl":format!("{origin}/v1/chat"),
        "proxyKey":PROXY_KEY,"customProxyRequestModel":"synthetic-proxy-model"})
}

async fn send(harness: &mut Harness, origin: Option<&str>) -> OwnerExecution {
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
    let mut ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("preparation did not become ready: {other:?}"),
    };
    if let Some(origin) = origin { ready.set_cohere_test_origin(origin); }
    finish(harness.execute(ready)).await
}

#[tokio::test]
async fn direct_cohere_sends_one_buffered_request_with_streaming_on() {
    let mut harness = cohere_harness(json!({"aiModel":"cohere-command-r-plus-04-2024","mainPrompt":"Prefill {{prefillsupported}}."}),
        json!({"cohereAPIKey":KEY,"useStreaming":true}), None);
    let before = harness.messages();
    let server = loopback::serve(vec![answer("Synthetic Cohere reply.")]).await;
    let execution = send(&mut harness, Some(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/v1/chat"));
    assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {KEY}").as_str()));
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    // The notes after the last chat become user turns, which the alternate-role rule merges into the last question.
    assert_eq!(body["message"], "Second question.\nsystem: Synthetic global note.\nsystem: Synthetic author note.");
    // The CBS reads the stock model's record, which has no prefill flag.
    assert!(body["preamble"].as_str().unwrap().starts_with("Prefill 0.\n\n"), "{body}");
    // `command-r-plus-04-2024` is the one stock model sent without `safety_mode`.
    for absent in ["model", "stream", "safety_mode"] { assert!(body.get(absent).is_none(), "{absent}: {body}"); }
    let rows = harness.messages();
    assert_eq!(rows[..before.len()], before[..]);
    assert_eq!(rows.len(), before.len() + 1);
    assert_eq!((&rows[before.len()]["data"], &rows[before.len()]["generationInfo"]["model"]),
        (&json!("Synthetic Cohere reply."), &json!("cohere-command-r-plus-04-2024")));
    assert!(!journal(&harness.store).contains(KEY));
}

#[tokio::test]
async fn custom_api_cohere_retries_a_failed_reply_and_records_the_custom_label() {
    let server = loopback::serve(vec![reply(400, r#"{"message":"Synthetic overload."}"#), answer("Synthetic proxy reply.")]).await;
    let mut harness = cohere_harness(custom_api_preset(&server.origin),
        json!({"cohereAPIKey":KEY,"requestRetrys":1,"customTokenizer":"cohere"}), None);
    let execution = send(&mut harness, None).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.path, "/v1/chat");
        assert_eq!(request.header("authorization"), Some(format!("Bearer {PROXY_KEY}").as_str()));
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        // `pushPrompts` joins the two notes into one system message for `reverse_proxy`, and `requestCohere` pops it into
        // the message behind its role until it reaches a user turn.
        assert_eq!((&body["message"], &body["safety_mode"]),
            (&json!("\nSecond question.system: \nSynthetic global note.\n\nSynthetic author note."), &json!("NONE")));
        assert!(body.get("model").is_none(), "{body}");
    }
    let row = harness.messages().pop().unwrap();
    assert_eq!((&row["data"], &row["generationInfo"]["model"]), (&json!("Synthetic proxy reply."), &json!("custom-synthetic-proxy-model")));
}

#[tokio::test]
async fn cohere_rejects_proxy_url_credentials_before_sending() {
    let server = loopback::serve(vec![answer("Unexpected reply.")]).await;
    let origin = server.origin.replacen("http://", "http://synthetic:password@", 1);
    let mut harness = cohere_harness(custom_api_preset(&origin), json!({"requestRetrys":0,"customTokenizer":"cohere"}), None);
    let before = harness.messages();
    let execution = send(&mut harness, None).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert!(server.requests().is_empty());
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status), ("network", None));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), json!("TypeError: URL includes credentials").to_string());
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn a_failed_cohere_reply_shows_the_reply_json_without_a_prefix() {
    let mut harness = cohere_harness(json!({"aiModel":"cohere-command-r"}), json!({"cohereAPIKey":KEY}), None);
    let before = harness.messages();
    let server = loopback::serve(vec![reply(400, r#"{"message":"Synthetic invalid request."}"#)]).await;
    let execution = send(&mut harness, Some(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 1);
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status, diagnostic.prefix), ("http", Some(400), None));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), r#"{"message":"Synthetic invalid request."}"#);
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn a_cohere_prompt_without_a_user_message_fails_before_any_request() {
    let server = loopback::serve(Vec::new()).await;
    let mut harness = cohere_harness(custom_api_preset(&server.origin),
        json!({"cohereAPIKey":KEY,"requestRetrys":2,"customTokenizer":"cohere"}), Some(json!([])));
    let before = harness.messages();
    let execution = send(&mut harness, None).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert!(server.requests().is_empty());
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.detail.as_deref(), diagnostic.failure.http_status, diagnostic.prefix),
        ("decode", Some("request-rejected"), None, None));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), NO_USER_MESSAGE);
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
}

fn replay_reply(reply_value: &Value) -> Reply {
    assert_eq!(reply_value["contentType"], "application/json");
    reply(reply_value["status"].as_u64().unwrap(), reply_value["body"].as_str().unwrap())
}

#[tokio::test]
#[ignore = "requires the fresh Cohere TypeScript Send capture"]
async fn live_cohere_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_COHERE_SEND_ORACLE").expect("fresh Cohere Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["command-r-buffered", "plus-04-2024-streaming-on", "custom-api-cohere", "command-r-08-2024-http-error", "custom-api-without-user-message"]);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = if db["preset"]["aiModel"] == "reverse_proxy" { &db["preset"]["proxyKey"] } else { &db["root"]["cohereAPIKey"] };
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
        ready.set_cohere_test_origin(&server.origin);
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
            // `requestCohere` alerts its `fail` text as it is.
            assert_eq!(diagnostic.prefix, None, "{id}");
            let status = expected_requests.last().map(|request| request["reply"]["status"].as_u64().unwrap() as u16);
            assert_eq!(diagnostic.failure.http_status, status, "{id}");
            assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), alerts[0]["msg"].as_str().unwrap(), "{id}");
            assert!(!journal(&harness.store).contains(key), "{id}");
            assert!(!format!("{execution:?}").contains(key), "{id}");
        } else {
            assert_reopened_send(&harness, &ticket, &execution, case, key);
        }
    }
}
