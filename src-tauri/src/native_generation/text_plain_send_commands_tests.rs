use super::{
    finish, journal, loopback, phase, service, setup_database, text_fixture, DispatchState, Harness, OwnerExecution, Phase,
    ReadyPreparation, Reply,
};
use super::super::inputs::SendMode;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const NOVELAI_TOKEN: &str = "synthetic-novelai-token-4b7e";
const NOVELLIST_KEY: &str = "synthetic-novellist-key-9724";
const OPENAI_KEY: &str = "sk-synthetic-legacy-instruct-key-2f81";

fn plain_harness(preset: Value, root: Value) -> Harness {
    plain_harness_from(text_fixture(), preset, root)
}

fn plain_harness_from(fixture: Value, preset: Value, root: Value) -> Harness {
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
    let ticket = harness.reserve();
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

fn novelai_bias_case(model: &str) -> (Value, Value) {
    let (input, capture) = super::buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/novelai/bias.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/novelai/bias.expected.json"),
    );
    let cases = input["cases"].as_array().unwrap();
    let index = cases.iter().position(|case| case["id"] == model).unwrap();
    let case = &cases[index];
    let output = &capture["cases"][index];
    assert_eq!(output["id"], model);
    let preset = json!({"aiModel":model,"bias":case["preset"],"character":{"bias":case["character"]}});
    (preset, output["result"].clone())
}

#[tokio::test]
async fn novelai_sends_one_buffered_request_and_cuts_the_reply_at_a_speaker_name() {
    let (mut preset, bias) = novelai_bias_case("novelai_kayra");
    preset["enableCustomFlags"] = json!(true);
    preset["customFlags"] = json!([7]);
    let mut harness = plain_harness(preset, json!({"novelai":{"token":NOVELAI_TOKEN},"useStreaming":true}));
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
    assert_eq!(body["parameters"]["logit_bias_exp"], bias, "Kayra bias sequences");
    assert!(body["input"].as_str().unwrap().contains("Second question."), "{body}");
    assert!(body["input"].as_str().unwrap().ends_with("Synthetic character:"), "{body}");
    assert!(body.get("stream").is_none() && body["parameters"].get("stream").is_none(), "{body}");
    assert_eq!(added_reply(&harness, &before), (json!("Synthetic NovelAI reply."), json!("novelai_kayra")));
    assert!(!journal(&harness.store).contains(NOVELAI_TOKEN));
}

#[tokio::test]
async fn a_novelai_reply_without_output_is_retried_and_fails_with_the_http_error_prefix() {
    let (preset, bias) = novelai_bias_case("novelai");
    let mut harness = plain_harness(preset, json!({"novelai":{"token":NOVELAI_TOKEN},"requestRetrys":1}));
    let before = harness.messages();
    let empty = r#"{"error":"Synthetic missing output."}"#;
    let server = loopback::serve(vec![reply(200, empty), reply(200, empty)]).await;
    let execution = send(&mut harness, Origin::NovelAi(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.path, "/ai/generate");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], "clio-v1");
        assert_eq!(body["parameters"]["logit_bias_exp"], bias, "Clio bias sequences on each attempt");
    }
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.http_status, diagnostic.prefix), ("decode", Some(200), Some("httpError")));
    assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()), empty);
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn novelai_override_encodes_bias_with_the_base_model_tokenizer() {
    let mut harness = plain_harness(json!({
        "aiModel":"gpt4o", "seperateModelsForAxModels":true, "seperateModels":{"model":"novelai"},
        "bias":[["Hello",1.5]]
    }), json!({"novelai":{"token":NOVELAI_TOKEN}}));
    let server = loopback::serve(vec![reply(200, r#"{"output":"Synthetic reply."}"#)]).await;
    let execution = send(&mut harness, Origin::NovelAi(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["model"], "clio-v1");
    assert_eq!(body["parameters"]["logit_bias_exp"], json!([{
        "sequence":[13225], "bias":1.5, "ensure_sequence_finish":false, "generate_once":true
    }]));
}

#[tokio::test]
async fn novelai_scrubs_stored_and_wire_credentials_from_replies_and_errors() {
    let key = "synthetic-novelai-override";
    let other = "synthetic-novelai-second";
    let api_key = "synthetic-novelai-api-key";
    let echoed = format!("ordinary-value {NOVELAI_TOKEN} {key} {other} {api_key}");
    let scrubbed = "ordinary-value [redacted] [redacted] [redacted] [redacted]";
    for error in [false, true] {
        let mut harness = plain_harness(json!({"aiModel":"novelai","bias":[["rain",1]]}), json!({
            "novelai":{"token":NOVELAI_TOKEN}, "applyAdditionalParamsToAll":true, "requestRetrys":0,
            "additionalParams":[["header::Authorization",format!("bEaReR  {key}")],
                ["header::authorization",format!("Bearer {other}")],["header::X-API-Key",api_key],["header::X-Label","ordinary-value"]]
        }));
        let (status, body) = if error { (400, json!({"error":echoed})) } else { (200, json!({"output":echoed})) };
        let server = loopback::serve(vec![reply(status, &body.to_string())]).await;
        let execution = send(&mut harness, Origin::NovelAi(&server.origin)).await;
        assert_eq!(server.requests()[0].header("authorization"), Some(format!("bEaReR  {key}, Bearer {other}").as_str()));
        assert_eq!(server.requests()[0].header("x-api-key"), Some(api_key));
        if error {
            assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
            let message = execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap();
            assert_eq!(String::from_utf16_lossy(message), json!({"error":scrubbed}).to_string(), "NovelAI diagnostic credentials");
        } else {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.messages().pop().unwrap()["data"], scrubbed, "NovelAI reply credentials");
        }
        for secret in [NOVELAI_TOKEN, key, other, api_key] {
            assert!(!journal(&harness.store).contains(secret));
            assert!(!format!("{execution:?}").contains(secret));
        }
    }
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
    assert!(body["text"].as_str().unwrap().ends_with("NaN"), "{body}");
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
    let server = loopback::serve(vec![
        reply(200, r#"{"data":["Shared name.」Synthetic character 「Old alternative.」"]}"#),
        reply(200, r#"{"data":["Continued.」Synthetic character 「New alternative.」"]}"#),
    ]).await;
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let row = harness.messages().pop().unwrap();
    assert_eq!((&row["role"], &row["data"]), (&json!("user"), &json!("「Shared name.」")));
    assert_eq!(row["responseVariants"]["candidates"][1]["messages"][0]["data"], "「Old alternative.」");

    harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let rows = harness.messages();
    assert_eq!(rows.len(), harness.message_count + 1);
    let continued = rows.last().unwrap();
    assert_eq!(continued["role"], "char");
    assert_eq!(continued["data"], "「Shared name.」「Continued.」");
    assert_ne!(continued["chatId"], row["chatId"]);
    assert_eq!(continued["responseVariants"]["groupId"], continued["chatId"]);
    let candidates = continued["responseVariants"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["messages"][0]["data"], continued["data"]);
    assert_eq!(candidates[1]["messages"][0]["data"], "「New alternative.」");
    assert_eq!(candidates[1]["messages"][0]["role"], "char");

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
    let api_key = "synthetic-novellist-api-key";
    let echoed = format!("{key} and {NOVELLIST_KEY} and {api_key}");
    for error in [false, true] {
        let mut harness = plain_harness(json!({"aiModel":"novellist"}), json!({
            "novellistAPI":NOVELLIST_KEY, "applyAdditionalParamsToAll":true, "requestRetrys":0,
            "additionalParams":[["header::Authorization",format!("bEaReR  {key}")],["header::X-API-Key",api_key]]
        }));
        let body = if error { json!({"error":format!("invalid token {echoed}")}) } else { json!({"data":[format!("{echoed}」")]}) };
        let server = loopback::serve(vec![reply(200, &body.to_string())]).await;
        let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
        assert_eq!(server.requests()[0].header("authorization"), Some(format!("bEaReR  {key}").as_str()));
        assert_eq!(server.requests()[0].header("x-api-key"), Some(api_key));
        if error {
            assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
            let message = execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap();
            assert_eq!(String::from_utf16_lossy(message), "invalid api key [redacted] and [redacted] and [redacted]");
        } else {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.messages().pop().unwrap()["data"], "「[redacted] and [redacted] and [redacted]」");
        }
        for secret in [key, NOVELLIST_KEY, api_key] {
            assert!(!journal(&harness.store).contains(secret));
            assert!(!format!("{execution:?}").contains(secret));
        }
    }
}

#[tokio::test]
async fn novellist_zero_results_complete_without_inserting_a_message() {
    // unstringlizeAIN removes the trailing speaker name, here the entire prefix of the empty reply.
    let continuing = SendMode::Continue { used_continue_tokens: 0 };
    for (mode, edit_tail) in [(SendMode::Ordinary, false), (continuing, false), (continuing, true)] {
        let mut fixture = text_fixture();
        fixture["root"]["personas"][0]["name"] = json!("Synthetic character 「");
        if mode.is_continue() {
            let tail = fixture["messages"].as_array_mut().unwrap().last_mut().unwrap();
            tail["role"] = json!("char");
            tail["generationInfo"] = json!({"stageTiming":{"stage1":2,"stage2":3}});
        }
        if edit_tail {
            fixture["character"]["triggerscript"] = json!([{"type":"output","conditions":[],"effect":[{
                "type":"v2ModifyChat","index":"2","indexType":"value","value":"Stored by the trigger.","valueType":"value","indent":0
            }]}]);
        }
        let mut harness = plain_harness_from(fixture, json!({"aiModel":"novellist"}), json!({"novellistAPI":NOVELLIST_KEY}));
        harness.intent.mode = mode;
        let mut expected = harness.messages();
        if edit_tail { expected.last_mut().unwrap()["data"] = json!("Stored by the trigger."); }
        let server = loopback::serve(vec![reply(200, r#"{"data":[""]}"#)]).await;
        let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{mode:?}: {execution:?}");
        assert!(execution.output.is_none());
        let rows = harness.messages();
        if mode.is_continue() {
            let timing = &rows.last().unwrap()["generationInfo"]["stageTiming"];
            for stage in ["stage3", "stage4"] {
                assert!(timing[stage].is_u64(), "{timing}");
                expected.last_mut().unwrap()["generationInfo"]["stageTiming"][stage] = timing[stage].clone();
            }
        }
        assert_eq!(rows, expected, "{mode:?}");
        let status = service::owner_status(&harness.store, &execution.result.as_ref().unwrap().ticket).unwrap();
        assert_eq!(status.output, super::OutputState::EmptyChoices);
    }
}

#[tokio::test]
async fn novellist_retries_and_shows_the_api_key_error_without_a_prefix() {
    let mut harness = plain_harness(json!({
        "aiModel":"novellist", "bias":[["{{char}}\\n夜",-1.5],["again",0]], "character":{"bias":[["again",2]]}
    }), json!({"novellistAPI":NOVELLIST_KEY,"requestRetrys":1}));
    let before = harness.messages();
    let error = json!({"error":format!("invalid token {NOVELLIST_KEY}, token expired")}).to_string();
    let server = loopback::serve(vec![reply(400, r#"{"message":"retry"}"#), reply(200, &error)]).await;
    let execution = send(&mut harness, Origin::NovelList(&server.origin)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["logit_bias"], "Synthetic character\n夜<<|>>again<<|>>again");
        assert_eq!(body["logit_bias_values"], "-1.5|0|2");
    }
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
async fn a_stored_parameter_the_request_cannot_hold_fails_with_its_name_before_anything_is_sent() {
    for (preset, root) in [
        (json!({"aiModel":"instructgpt35"}), json!({"openAIKey":OPENAI_KEY,"additionalParams":[["prompt.inner","1"]],"applyAdditionalParamsToAll":true})),
        (json!({"aiModel":"novellist"}), json!({"novellistAPI":NOVELLIST_KEY,"additionalParams":[["text.inner","1"]],"applyAdditionalParamsToAll":true})),
        (json!({"aiModel":"novelai_kayra"}), json!({"novelai":{"token":NOVELAI_TOKEN},"additionalParams":[["input.inner","1"]],"applyAdditionalParamsToAll":true})),
    ] {
        let mut harness = plain_harness(preset.clone(), root);
        let before = harness.messages();
        let server = loopback::serve(vec![]).await;
        let origin = match preset["aiModel"].as_str().unwrap() {
            "instructgpt35" => Origin::LegacyInstruct(&server.origin),
            "novellist" => Origin::NovelList(&server.origin),
            _ => Origin::NovelAi(&server.origin),
        };
        let execution = send(&mut harness, origin).await;
        assert_eq!(phase(&execution), Phase::Failed, "{preset}");
        let message = String::from_utf16_lossy(execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap());
        assert_eq!(message, "Cannot create property 'inner' on string", "{preset}");
        assert_eq!(harness.messages(), before, "{preset}");
        assert!(server.requests().is_empty(), "{preset}");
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
async fn a_legacy_instruct_reply_reports_why_it_ended() {
    let mut harness = plain_harness(json!({"aiModel":"instructgpt35"}), json!({"openAIKey":OPENAI_KEY}));
    let server = loopback::serve(vec![reply(200, r#"{"choices":[{"text":"Cut.","finish_reason":"length"}]}"#)]).await;
    let mut ready = ready(&mut harness, Origin::LegacyInstruct(&server.origin)).await;
    assert_eq!(ready.first_finish_reasons().await, [Some("length".to_owned())]);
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
