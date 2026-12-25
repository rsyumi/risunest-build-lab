use super::{
    finish, journal, loopback, phase, Harness, Phase, RegistryLimits, Reply,
    openai_send_oracle_support::{assert_reopened_send, assert_request, replay_reply},
    owner, page_host, service, setup_database, wait_for_live_text, ReadyPreparation,
};
use crate::persistent_store::generation::preparation_tests::{database, openrouter_catalog};
use serde_json::{json, Value};

fn free_harness(instruct: bool) -> Harness {
    setup_database(database(&json!({
        "root":{"openrouterKey":"synthetic-router","openAIKey":"synthetic-unrelated","useStreaming":true,"requestRetrys":0},
        "preset":{"aiModel":"openrouter","openrouterRequestModel":"risu/free","useInstructPrompt":instruct,"instructChatTemplate":"chatml"}
    })))
}

fn catalog_reply(catalog: &Value) -> Reply {
    Reply::Respond { status: "200 OK", body: serde_json::to_vec(catalog).unwrap() }
}

#[tokio::test]
async fn openrouter_free_stream_resolves_before_dispatch() {
    for instruct in [false, true] {
        check_free_stream(free_harness(instruct), instruct, None).await;
    }
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let renamed = setup_database(database(&json!({
        "root":{"openrouterKey":"synthetic-router","useStreaming":true,"requestRetrys":0},
        "preset":{"aiModel":"openrouter","openrouterRequestModel":"risu/free","useInstructPrompt":true,
            "instructChatTemplate":"jinja","JinjaTemplate":"Character: {{ risu_char }}"},
        "character":{"triggerscript":[{"type":"start","comment":"","conditions":[],
            "effect":[{"type":"triggerlua","code":"function onStart(id) setName(id, 'Router character') end"}]}]}
    })));
    check_free_stream(renamed, true, Some("Character: Router character")).await;
}

async fn check_free_stream(mut harness: Harness, instruct: bool, prompt: Option<&str>) {
    let mut ready = harness.ready().await;
    let stream = replay_reply(&json!({
        "contentType":"text/event-stream",
        "body":"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Synthetic reply.\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata: [DONE]\r\n\r\n"
    }));
    let server = loopback::serve(vec![catalog_reply(&openrouter_catalog()), stream]).await;
    ready.set_openrouter_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("GET", "/api/v1/models"));
    assert!(requests[0].header("authorization") == Some("Bearer synthetic-router"));
    assert!(requests[0].body.is_empty());
    assert_eq!((requests[1].method.as_str(), requests[1].path.as_str()), ("POST", "/api/v1/chat/completions"));
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body["model"], "synthetic/first");
    assert_eq!(body["stream"], true);
    if instruct {
        assert!(body.get("messages").is_none());
        if let Some(prompt) = prompt {
            assert_eq!(body["prompt"], prompt);
        } else {
            assert!(body["prompt"].as_str().unwrap().ends_with("<|im_start|>assistant\n"));
        }
    } else {
        assert!(body["messages"].is_array());
        assert!(body.get("prompt").is_none());
    }
    assert_eq!(phase(&execution), Phase::Completed);
    let messages = harness.messages();
    let row = messages.last().unwrap();
    assert_eq!(row["data"], "Synthetic reply.");
    assert_eq!(row["generationInfo"]["model"], "openrouter-risu/free");
}

#[tokio::test]
async fn a_send_and_its_fallback_key_the_prompt_cache_with_their_chat() {
    let respond = |status, body: Value| Reply::Respond { status, body: body.to_string().into_bytes() };
    let server = loopback::serve(vec![respond("400 Bad Request", json!({"error":{"message":"Rejected"}})),
        respond("200 OK", json!({"status":"completed","output_text":"Second."}))]).await;
    let mut harness = setup_database(database(&json!({
        "root":{"openrouterKey":"synthetic-router","requestRetrys":0,"customModels":[{"id":"xcustom:::second","name":"Second",
            "internalId":"gpt-5.6-luna","format":18,"url":format!("{}/v1/responses", server.origin),"flags":[6],"key":"synthetic-second","params":""}]},
        "preset":{"aiModel":"openrouter","openrouterRequestModel":"gpt-5.6","fallbackModels":{"model":["","xcustom:::second"]},
            "promptTemplate":[{"type":"chat","rangeStart":0,"rangeEnd":"end"},{"type":"cache","name":"","depth":1,"role":"all"}]}
    })));
    let mut ready = harness.ready().await;
    ready.set_openrouter_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.iter().map(|request| request.path.as_str()).collect::<Vec<_>>(), ["/api/v1/chat/completions", "/v1/responses"]);
    for request in &requests {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["prompt_cache_key"], "conversation", "{}", request.path);
    }
}

#[tokio::test]
async fn openrouter_free_lookup_stops_without_dispatch() {
    for cancel in [false, true] {
        let mut harness = free_harness(false);
        let before = harness.messages();
        let ticket = harness.reserve();
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let reply = if cancel { Reply::HoldHeaders } else { catalog_reply(&json!({"data":[]})) };
        let server = loopback::serve(vec![reply]).await;
        ready.set_openrouter_test_origin(&server.origin);
        let running = harness.execute(ready);
        if cancel {
            server.seen().await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("GET", "/api/v1/models"));
        assert_eq!(phase(&execution), if cancel { Phase::Cancelled } else { Phase::Failed });
        if !cancel {
            assert_eq!(execution.diagnostic.as_ref().and_then(|error| error.failure.detail.as_deref()), Some("openrouter-catalog"));
        }
        assert_eq!(harness.messages(), before);
        assert!(!journal(&harness.store).contains("synthetic-router"));
    }
}

#[tokio::test]
#[ignore = "requires the fresh stock OpenRouter TypeScript Send capture"]
async fn live_openrouter_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_OPENROUTER_SEND_ORACLE")
        .expect("fresh OpenRouter Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(
        cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["selected-buffered", "auto-stream", "bound-stop", "instruct-buffered", "instruct-jinja-stream", "free-buffered", "glm5-tokenizer-buffered"],
    );
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = db["root"]["openrouterKey"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = db["presets"].clone();
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        harness.intent.effective_preset_id = case["effectivePresetId"].as_str().unwrap().into();
        harness.intent.host = Some(page_host());
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let expected_requests = case["requests"].as_array().unwrap();
        assert!(case["decline"].is_null(), "{id}: unexpected refusal");
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
            .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };
        let catalog = case.get("catalog");
        assert_eq!(catalog.is_some(), id == "free-buffered");
        let replies = catalog.into_iter().map(|lookup| catalog_reply(&lookup["reply"]))
            .chain(expected_requests.iter().map(|request| replay_reply(&request["reply"])));
        let server = loopback::serve(replies.collect()).await;
        ready.set_openrouter_test_origin(&server.origin);
        let running = harness.execute(ready);
        let stopped = case["stopped"] == true;
        let expected_output = &case["output"];
        if stopped {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
                .unwrap_or_else(|| panic!("{id}: no live stream after dispatch"));
            let expected_text = expected_output["text"].as_str().unwrap();
            wait_for_live_text(&live, |text| text == expected_text).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            server.stream_closed().await;
        }
        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected_requests.len() + usize::from(catalog.is_some()), "{id}");
        let mut requests = requests.iter();
        if let Some(lookup) = catalog {
            let request = requests.next().unwrap();
            assert_eq!(format!("https://openrouter.ai{}", request.path), lookup["url"].as_str().unwrap());
            assert_eq!(request.method, lookup["method"].as_str().unwrap());
            assert!(request.body.is_empty());
            for (name, value) in lookup["headers"].as_object().unwrap() {
                assert!(request.header(name) == value.as_str(), "{id}: catalog header {name}");
            }
        }
        for (request, expected) in requests.zip(expected_requests) {
            assert_request(request, expected, "https://openrouter.ai", id);
        }
        assert_reopened_send(&harness, &ticket, &execution, case, key);
    }
}
