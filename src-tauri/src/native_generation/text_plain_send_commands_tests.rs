use super::{
    finish, journal, loopback, phase, service, setup_database, text_fixture, DispatchState, GenerationError, Harness, OwnerExecution, Phase,
    PreparationError, ReadyPreparation, Reply,
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const NOVELAI_TOKEN: &str = "synthetic-novelai-token-4b7e";
const NOVELLIST_KEY: &str = "synthetic-novellist-key-9724";
const OPENAI_KEY: &str = "sk-synthetic-legacy-instruct-key-2f81";

fn plain_harness(preset: Value, root: Value) -> Harness {
    let fixture = text_fixture();
    let mut database = fixture["root"].clone();
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = fixture["messages"].clone();
    let mut character = fixture["character"].clone();
    for (key, value) in preset.get("character").and_then(Value::as_object).into_iter().flatten() { character[key] = value.clone(); }
    character["chats"] = json!([conversation]);
    database["characters"] = json!([character]);
    let mut record = fixture["preset"].clone();
    for (key, value) in preset.as_object().unwrap() { if key != "character" { record[key] = value.clone(); } }
    database["botPresets"] = json!([record]);
    setup_database(database)
}

fn reply(status: u64, body: &str) -> Reply {
    let status = match status { 200 => "200 OK", 400 => "400 Bad Request", other => panic!("unexpected reply status {other}") };
    Reply::Respond { status, body: body.as_bytes().to_vec() }
}

enum Origin<'a> { NovelAi(&'a str), NovelList(&'a str), LegacyInstruct(&'a str), None }

async fn ready(harness: &mut Harness, origin: Origin<'_>) -> super::ReadyOllama {
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
    let mut ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("preparation did not become ready: {other:?}"),
    };
    match origin {
        Origin::NovelAi(origin) => ready.set_novelai_test_origin(origin),
        Origin::NovelList(origin) => ready.set_novellist_test_origin(origin),
        Origin::LegacyInstruct(origin) => ready.set_legacy_instruct_test_origin(origin),
        Origin::None => {}
    }
    ready
}

async fn send(harness: &mut Harness, origin: Origin<'_>) -> OwnerExecution {
    let ready = ready(harness, origin).await;
    finish(harness.execute(ready)).await
}

fn added_reply(harness: &Harness, before: &[Value]) -> (Value, Value) {
    let rows = harness.messages();
    assert_eq!(rows[..before.len()], before[..]);
    assert_eq!(rows.len(), before.len() + 1);
    (rows[before.len()]["data"].clone(), rows[before.len()]["generationInfo"]["model"].clone())
}

#[tokio::test]
async fn novelai_sends_one_buffered_request_and_cuts_the_reply_at_a_speaker_name() {
    let mut harness = plain_harness(json!({"aiModel":"novelai_kayra","enableCustomFlags":true,"customFlags":[7]}),
        json!({"novelai":{"token":NOVELAI_TOKEN},"useStreaming":true}));
    let before = harness.messages();
    let output = json!({"output":"Synthetic NovelAI reply.\nSynthetic character: the next turn"}).to_string();
    let server = loopback::serve(vec![reply(200, &output)]).await;
    let execution = send(&mut harness, Origin::NovelAi(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/ai/generate"));
    assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {NOVELAI_TOKEN}").as_str()));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!((&body["model"], &body["parameters"]["max_length"], &body["parameters"]["use_string"]), (&json!("kayra-v1"), &json!(64), &json!(true)));
    assert!(body["input"].as_str().unwrap().starts_with("Synthetic main.\n\nSynthetic description."), "{body}");
    assert!(body["input"].as_str().unwrap().contains("Second question."), "{body}");
    assert!(body.get("stream").is_none() && body["parameters"].get("stream").is_none(), "{body}");
    assert_eq!(added_reply(&harness, &before), (json!("Synthetic NovelAI reply."), json!("novelai_kayra")));
    assert!(!journal(&harness.store).contains(NOVELAI_TOKEN));
}

#[tokio::test]
async fn a_novelai_reply_without_output_is_retried_and_fails_with_the_http_error_prefix() {
    let mut harness = plain_harness(json!({"aiModel":"novelai"}), json!({"novelai":{"token":NOVELAI_TOKEN},"requestRetrys":1}));
    let before = harness.messages();
    let empty = r#"{"error":"Synthetic missing output."}"#;
    let server = loopback::serve(vec![reply(200, empty), reply(200, empty)]).await;
    let execution = send(&mut harness, Origin::NovelAi(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.path, "/ai/generate");
        assert_eq!(serde_json::from_slice::<Value>(&request.body).unwrap()["model"], "clio-v1");
    }
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status, diagnostic.prefix), ("decode", Some(200), Some("httpError")));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), empty);
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn novellist_stores_speaker_lines_as_variants_of_one_buffered_reply() {
    let mut harness = plain_harness(json!({"aiModel":"novellist_damsel"}), json!({
        "novellistAPI":NOVELLIST_KEY, "useStreaming":true
    }));
    let before = harness.messages();
    let output = json!({"data":[format!("First.」Synthetic user 「Second. {NOVELLIST_KEY}」")]}).to_string();
    let server = loopback::serve(vec![reply(200, &output)]).await;
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "//api"));
    assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {NOVELLIST_KEY}").as_str()));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!((&body["model"], &body["length"]), (&json!("damsel"), &json!(64)));
    assert!(body["text"].as_str().unwrap().contains("Second question."), "{body}");
    assert!(body.get("stream").is_none(), "{body}");
    assert_eq!(added_reply(&harness, &before), (json!("「First.」"), json!("novellist_damsel")));
    let row = harness.messages().pop().unwrap();
    assert_eq!(row["role"], "char");
    let candidates = row["responseVariants"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["messages"][0]["data"], "「First.」");
    assert_eq!(candidates[1]["messages"][0]["data"], "「Second. [redacted]」");
    assert_eq!(candidates[1]["messages"][0]["role"], "char");
    assert!(!journal(&harness.store).contains(NOVELLIST_KEY));
}

#[tokio::test]
async fn novellist_same_name_stores_the_first_speaker_as_user() {
    let mut personas = text_fixture()["root"]["personas"].clone();
    personas[0]["name"] = json!("Synthetic character");
    let root = json!({"personas":personas,"novellistAPI":NOVELLIST_KEY});
    let mut harness = plain_harness(json!({"aiModel":"novellist"}), root.clone());
    let server = loopback::serve(vec![reply(200, r#"{"data":["Shared name.」"]}"#)]).await;
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let row = harness.messages().pop().unwrap();
    assert_eq!((&row["role"], &row["data"]), (&json!("user"), &json!("「Shared name.」")));

    let mut harness = super::plugin_editoutput::sampled(plain_harness(json!({"aiModel":"novellist"}), root), 1, 0);
    let server = loopback::serve(vec![reply(200, r#"{"data":["A.」Synthetic character 「B.」"]}"#)]).await;
    let ready = ready(&mut harness, Origin::NovelList(&server.origin)).await;
    let hooks = [json!({"text":"「A.」","value":"A!","latest":harness.messages().last().unwrap()["data"]}),
        json!({"text":"「B.」","value":"B!","latest":"A!","latestRole":"user"})];
    let execution = super::plugin_editoutput::replay_multigen(&harness, ready, &hooks).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let row = harness.messages().pop().unwrap();
    assert_eq!((&row["role"], &row["data"]), (&json!("user"), &json!("A!")));
    let candidates = row["responseVariants"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), hooks.len());
    for (index, hook) in hooks.iter().enumerate() {
        let copy = &candidates[index]["messages"][0];
        assert_eq!(copy["role"], "user");
        assert_eq!(copy["data"], hook["value"]);
    }
}

#[tokio::test]
async fn novellist_scrubs_the_overridden_and_stored_keys_from_replies_and_errors() {
    let key = "synthetic-alternate-credential-7451";
    let echoed = format!("{key} and {NOVELLIST_KEY}");
    for error in [false, true] {
        let mut harness = plain_harness(json!({"aiModel":"novellist"}), json!({
            "novellistAPI":NOVELLIST_KEY, "applyAdditionalParamsToAll":true, "requestRetrys":0,
            "additionalParams":[["header::Authorization",format!("bEaReR  {key}")]]
        }));
        let body = if error { json!({"error":format!("invalid token {echoed}")}) } else { json!({"data":[format!("{echoed}」")]}) };
        let server = loopback::serve(vec![reply(200, &body.to_string())]).await;
        let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
        assert_eq!(server.requests()[0].header("authorization"), Some(format!("bEaReR  {key}").as_str()));
        if error {
            assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
            let message = execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap();
            assert_eq!(String::from_utf16_lossy(message), "invalid api key [redacted] and [redacted]");
        } else {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.messages().pop().unwrap()["data"], "「[redacted] and [redacted]」");
        }
        for secret in [key, NOVELLIST_KEY] {
            assert!(!journal(&harness.store).contains(secret));
            assert!(!format!("{execution:?}").contains(secret));
        }
    }
}

#[tokio::test]
async fn novellist_zero_results_complete_without_inserting_a_message() {
    // unstringlizeAIN removes the trailing speaker name, here the entire prefix of the empty reply.
    let mut personas = text_fixture()["root"]["personas"].clone();
    personas[0]["name"] = json!("Synthetic character 「");
    let mut harness = plain_harness(json!({"aiModel":"novellist"}), json!({"personas":personas,"novellistAPI":NOVELLIST_KEY}));
    let before = harness.messages();
    let server = loopback::serve(vec![reply(200, r#"{"data":[""]}"#)]).await;
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
    let status = service::owner_status(&harness.store, &execution.result.as_ref().unwrap().ticket).unwrap();
    assert_eq!(status.output, super::OutputState::EmptyChoices);
}

#[tokio::test]
async fn novellist_retries_and_shows_the_api_key_error_without_a_prefix() {
    let mut harness = plain_harness(json!({"aiModel":"novellist"}), json!({"novellistAPI":NOVELLIST_KEY,"requestRetrys":1}));
    let before = harness.messages();
    let error = json!({"error":format!("invalid token {NOVELLIST_KEY}, token expired")}).to_string();
    let server = loopback::serve(vec![reply(400, r#"{"message":"retry"}"#), reply(200, &error)]).await;
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status, diagnostic.prefix), ("decode", Some(200), None));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), "invalid api key [redacted], token expired");
    assert_eq!(harness.messages(), before);
    assert!(!journal(&harness.store).contains(NOVELLIST_KEY));
}

#[tokio::test]
#[ignore = "requires the fresh NovelList TypeScript Send capture"]
async fn live_novellist_send_matches_fresh_typescript_oracle() {
    use super::openai_send_oracle_support::{assert_reopened_send, assert_request};
    let path = std::env::var_os("RISUNEST_STOCK_NOVELLIST_SEND_ORACLE").expect("fresh NovelList Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["two-speakers", "damsel-streaming-on", "empty-text", "zero-results", "error-token", "same-name"]);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = db["root"]["novellistAPI"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = json!([db["preset"]]);
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let expected = case["requests"].as_array().unwrap();
        let server = loopback::serve(expected.iter().map(|request| {
            let value = &request["reply"];
            assert_eq!(value["contentType"], "application/json");
            reply(value["status"].as_u64().unwrap(), value["body"].as_str().unwrap())
        }).collect()).await;
        let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected.len(), "{id}: {execution:?}");
        for (request, expected) in requests.iter().zip(expected) {
            assert_request(request, expected, "https://api.tringpt.com", id);
        }
        if !case["output"].is_null() {
            let ticket = &execution.result.as_ref().unwrap().ticket;
            assert_reopened_send(&harness, ticket, &execution, case, key);
            let row = harness.messages().pop().unwrap();
            let variants = row["responseVariants"]["candidates"].as_array().into_iter().flatten().map(|candidate| {
                let message = &candidate["messages"][0];
                json!({"role":message["role"], "text":message["data"]})
            }).collect::<Vec<_>>();
            assert_eq!(json!(variants), case["variants"], "{id}");
        } else {
            assert!(execution.output.is_none(), "{id}");
            assert_eq!(harness.messages(), before, "{id}");
            if case["returned"] == true {
                assert_eq!(phase(&execution), Phase::Completed, "{id}");
            } else {
                assert_eq!(phase(&execution), Phase::Failed, "{id}");
                let diagnostic = execution.diagnostic.as_ref().unwrap();
                assert_eq!(diagnostic.prefix, None, "{id}");
                assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), case["alerts"][0]["msg"].as_str().unwrap(), "{id}");
            }
        }
        assert!(!journal(&harness.store).contains(key), "{id}");
        assert!(!format!("{execution:?}").contains(key), "{id}");
    }
}

#[tokio::test]
async fn novelai_and_novellist_refuse_a_logit_bias_before_the_send() {
    for preset in [
        json!({"aiModel":"novelai","bias":[["synthetic",5]]}), json!({"aiModel":"novelai","character":{"bias":[["synthetic",5]]}}),
        json!({"aiModel":"novellist","bias":[["synthetic",5]]}), json!({"aiModel":"novellist_damsel","character":{"bias":[["synthetic",5]]}}),
    ] {
        let mut harness = plain_harness(preset.clone(), json!({"novelai":{"token":NOVELAI_TOKEN}}));
        assert!(matches!(service::reserve_ollama(&mut harness.store, &harness.intent),
            Err(GenerationError::Preparation(PreparationError::Unsupported(field))) if field == "logitBias"), "{preset}");
    }
}

#[tokio::test]
async fn a_stored_parameter_the_request_cannot_hold_refuses_the_route_before_the_send() {
    for (preset, root) in [
        (json!({"aiModel":"instructgpt35"}), json!({"openAIKey":OPENAI_KEY,"additionalParams":[["prompt.inner","1"]],"applyAdditionalParamsToAll":true})),
        (json!({"aiModel":"novellist"}), json!({"novellistAPI":NOVELLIST_KEY,"additionalParams":[["text.inner","1"]],"applyAdditionalParamsToAll":true})),
        (json!({"aiModel":"novelai_kayra"}), json!({"novelai":{"token":NOVELAI_TOKEN},"additionalParams":[["input.inner","1"]],"applyAdditionalParamsToAll":true})),
    ] {
        let mut harness = plain_harness(preset.clone(), root);
        assert!(matches!(service::reserve_ollama(&mut harness.store, &harness.intent),
            Err(GenerationError::Preparation(PreparationError::Unsupported(field))) if field == "additional-parameter-receiver"), "{preset}");
    }
}

#[tokio::test]
async fn legacy_instruct_sends_one_buffered_completion_and_strips_the_markers() {
    let mut harness = plain_harness(json!({"aiModel":"instructgpt35","enableCustomFlags":true,"customFlags":[7]}),
        json!({"openAIKey":OPENAI_KEY,"useStreaming":true}));
    let before = harness.messages();
    let server = loopback::serve(vec![reply(200, &json!({"choices":[{"text":"##\nSynthetic legacy reply."}]}).to_string())]).await;
    let execution = send(&mut harness, Origin::LegacyInstruct(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/v1/completions"));
    assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {OPENAI_KEY}").as_str()));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!((&body["model"], &body["max_tokens"]), (&json!("gpt-3.5-turbo-instruct"), &json!(64)));
    let prompt = body["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("\n## Instruction\nSynthetic main.\n\nSynthetic description."), "{prompt}");
    assert!(prompt.contains("\n## User\nSecond question.") && prompt.ends_with("\n## Response\n"), "{prompt}");
    assert!(body.get("stream").is_none(), "{body}");
    assert_eq!(added_reply(&harness, &before), (json!("Synthetic legacy reply."), json!("instructgpt35")));
    assert!(!journal(&harness.store).contains(OPENAI_KEY));
}

#[tokio::test]
async fn a_rejected_legacy_instruct_reply_is_retried_and_fails_with_the_http_error_prefix() {
    let mut harness = plain_harness(json!({"aiModel":"instructgpt35"}), json!({"openAIKey":OPENAI_KEY,"requestRetrys":1}));
    let before = harness.messages();
    let rejected = r#"{"error":{"message":"Synthetic invalid request."}}"#;
    let server = loopback::serve(vec![reply(400, rejected), reply(400, rejected)]).await;
    let execution = send(&mut harness, Origin::LegacyInstruct(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status, diagnostic.prefix), ("http", Some(400), Some("httpError")));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), rejected);
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn a_legacy_instruct_reply_without_choices_fails_once_without_a_retry() {
    let mut harness = plain_harness(json!({"aiModel":"instructgpt35"}), json!({"openAIKey":OPENAI_KEY,"requestRetrys":2}));
    let before = harness.messages();
    let server = loopback::serve(vec![reply(200, "{}"), reply(200, "{}"), reply(200, "{}")]).await;
    let execution = send(&mut harness, Origin::LegacyInstruct(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 1);
    let failure = &execution.diagnostic.as_ref().unwrap().failure;
    assert_eq!((failure.category.as_str(), failure.detail.as_deref(), failure.http_status), ("decode", Some("unsupported-reply"), Some(200)));
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn echo_answers_its_stored_message_after_the_stored_delay() {
    let mut harness = plain_harness(json!({"aiModel":"echo_model"}), json!({"echoMessage":"Synthetic echo reply.","echoDelay":0.2}));
    let before = harness.messages();
    let ready = ready(&mut harness, Origin::None).await;
    let started = Instant::now();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert!(started.elapsed() >= Duration::from_millis(200), "{:?}", started.elapsed());
    assert_eq!(added_reply(&harness, &before), (json!("Synthetic echo reply."), json!("echo_model")));
}

#[tokio::test]
async fn stopping_an_echo_send_ends_its_delay() {
    // Ten minutes: the owner finishes only because Stop ends the wait.
    let mut harness = plain_harness(json!({"aiModel":"echo_model"}), json!({"echoMessage":"Synthetic echo reply.","echoDelay":600}));
    let before = harness.messages();
    let ready = ready(&mut harness, Origin::None).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    tokio::time::timeout(Duration::from_secs(10), async {
        while harness.evidence(&ticket).dispatch != DispatchState::Issued { tokio::time::sleep(Duration::from_millis(5)).await; }
    }).await.expect("the Echo send did not dispatch");
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!(harness.messages(), before);
}
