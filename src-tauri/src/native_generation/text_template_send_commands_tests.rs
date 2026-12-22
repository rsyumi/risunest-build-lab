use super::{
    finish, journal, loopback, phase, service, setup_database, text_fixture, GenerationError, Harness, OwnerExecution, Phase,
    PreparationError, ReadyPreparation, Reply,
};
use serde_json::{json, Value};

const MANCER_KEY: &str = "synthetic-mancer-header-4b7e";
const OVERLOAD: &str = r#"{"detail":"Synthetic overload."}"#;

fn text_harness(preset: Value, root: Value) -> Harness {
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

fn ok(body: Value) -> Reply { Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() } }

fn overloaded() -> Reply { Reply::Respond { status: "500 Internal Server Error", body: OVERLOAD.as_bytes().to_vec() } }

async fn send(harness: &mut Harness) -> OwnerExecution {
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
    let ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("preparation did not become ready: {other:?}"),
    };
    finish(harness.execute(ready)).await
}

fn body(request: &loopback::Request) -> Value { serde_json::from_slice(&request.body).unwrap() }

fn stored_reply(harness: &Harness, before: &[Value]) -> (Value, Value) {
    let rows = harness.messages();
    assert_eq!(rows[..before.len()], before[..]);
    assert_eq!(rows.len(), before.len() + 1);
    let row = &rows[before.len()];
    (row["data"].clone(), row["generationInfo"]["model"].clone())
}

fn shown(execution: &OwnerExecution) -> (String, Option<u16>, Option<&'static str>, String) {
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    (diagnostic.failure.category.clone(), diagnostic.failure.http_status, diagnostic.prefix,
        String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()))
}

// Kobold sends one buffered request even with streaming on, its prompt rendered with the stored template.
#[tokio::test]
async fn kobold_sends_the_rendered_chat_template_and_stores_the_reply() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Synthetic Kobold reply."}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"kobold","koboldURL":server.origin,"instructChatTemplate":"chatml"}),
        json!({"useStreaming":true}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/api/v1/generate"));
    assert_eq!(requests[0].header("x-api-key"), None);
    let body = body(&requests[0]);
    let prompt = body["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("<|im_start|>system\nSynthetic main.") && prompt.ends_with("<|im_end|>\n<|im_start|>assistant\n"), "{prompt}");
    assert!(prompt.contains("<|im_start|>user\nSecond question."), "{prompt}");
    assert_eq!((&body["max_length"], &body["max_context_length"], &body["n"]), (&json!(64), &json!(4000), &json!(1)));
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic Kobold reply."), json!("kobold")));
}

// The Jinja template reads the local clock, persona and character names; the reply loses its `##\n` markers.
#[tokio::test]
async fn ooba_sends_a_jinja_template_with_the_names_and_stores_the_cleaned_reply() {
    let server = loopback::serve(vec![ok(json!({"choices":[{"text":"Synthetic ##\nOoba reply."}]}))]).await;
    let template = "{{ strftime_now('%Y-%m-%d %H:%M %b %B') }}\n{% for message in messages %}[{{ message.role }}|{{ risu_user }}|{{ risu_char }}] {{ message.content }}\n{% endfor %}";
    let mut harness = text_harness(json!({"aiModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin),
        "instructChatTemplate":"jinja","JinjaTemplate":template}), json!({}));
    let now = 1_790_805_900_000_i64; // 2026-09-30 22:05 UTC.
    let months = |prefix: &str| (1..=12).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>();
    harness.intent.host = Some(serde_json::from_value(json!({
        "timeZone": {"transitions": [[0, 0], [now, 32_400_000]], "end": now + 86_400_000},
        "monthNames": {"short": months("short"), "long": months("long")}, "regexExcluded": false
    })).unwrap());
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.pin_template_clock(now as f64);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/v1/completions"));
    assert_eq!(requests[0].header("x-api-key"), None);
    let body = body(&requests[0]);
    let prompt = body["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("2026-10-01 07:05 short10 long10\n[system|Synthetic user|Synthetic character] Synthetic main."), "{prompt}");
    assert!(prompt.contains("[user|Synthetic user|Synthetic character] Second question."), "{prompt}");
    assert!(body["stop"].as_array().unwrap().contains(&json!("Synthetic user:")), "{body}");
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic Ooba reply."), json!("ooba")));
}

// The stored stop strings go through the send's CBS after their `\n` escapes are read.
#[tokio::test]
async fn mancer_sends_its_header_and_the_evaluated_stop_strings() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Synthetic Mancer reply."}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"mancer","textgenWebUIBlockingURL":format!("{}/api", server.origin),
        "instructChatTemplate":"chatml","localStopStrings":["{{user}}:\\n","END"]}), json!({"mancerHeader":MANCER_KEY}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/api/v1/generate"));
    assert_eq!(requests[0].header("x-api-key"), Some(MANCER_KEY));
    let body = body(&requests[0]);
    assert_eq!(body["stopping_strings"], json!(["Synthetic user:\n", "END"]));
    assert!(body["prompt"].as_str().unwrap().ends_with("<|im_start|>assistant\n"), "{body}");
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic Mancer reply."), json!("mancer")));
    assert!(!journal(&harness.store).contains(MANCER_KEY));
}

// A streamed Mancer reply arrives over a WebSocket, which the native route does not open.
#[tokio::test]
async fn a_streamed_mancer_send_is_refused_before_reservation() {
    let server = loopback::serve(Vec::new()).await;
    let mut harness = text_harness(json!({"aiModel":"mancer","textgenWebUIBlockingURL":format!("{}/api", server.origin)}),
        json!({"mancerHeader":MANCER_KEY,"useStreaming":true}));
    let error = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_err();
    assert!(matches!(&error, GenerationError::Preparation(PreparationError::Unsupported(name)) if name == "useStreaming"), "{error:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn kobold_rejects_url_credentials_before_sending() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Unexpected reply."}]}))]).await;
    let url = server.origin.replacen("http://", "http://synthetic:password@", 1);
    let mut harness = text_harness(json!({"aiModel":"kobold","koboldURL":url}), json!({"requestRetrys":0}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert!(server.requests().is_empty());
    assert_eq!(shown(&execution), ("network".into(), None, None, json!("TypeError: URL includes credentials").to_string()));
    assert_eq!(harness.messages(), before);
}

// `requestKobold` fails with `noRetry` and the reply as it is.
#[tokio::test]
async fn a_failed_kobold_reply_is_not_sent_again() {
    let server = loopback::serve(vec![overloaded(), ok(json!({"results":[{"text":"Unexpected retry."}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"kobold","koboldURL":server.origin}), json!({"requestRetrys":1}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 1);
    assert_eq!(shown(&execution), ("http".into(), Some(500), None, OVERLOAD.into()));
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn a_failed_ooba_reply_is_sent_again_and_carries_the_http_error_prefix() {
    let server = loopback::serve(vec![overloaded(), overloaded()]).await;
    let mut harness = text_harness(json!({"aiModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin)}),
        json!({"requestRetrys":1}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(shown(&execution), ("http".into(), Some(500), Some("httpError"), OVERLOAD.into()));
    assert_eq!(harness.messages(), before);
}

// `applyChatTemplate` throws before any request; TS shows the error's message.
#[tokio::test]
async fn a_chat_template_error_fails_the_send_with_the_typescript_message() {
    for (model, kind, message) in [("kobold", "", "Template type is not set"),
        ("ooba", "jinja", "오류 😀"),
        ("ooba", "synthetic-unknown", "Cannot read properties of undefined (reading 'endsWith')")] {
        let server = loopback::serve(Vec::new()).await;
        let url = if model == "kobold" { "koboldURL" } else { "textgenWebUIBlockingURL" };
        let mut harness = text_harness(json!({"aiModel":model,url:format!("{}/api", server.origin),"instructChatTemplate":kind,
            "JinjaTemplate":"{{ raise_exception('오류 😀') }}"}),
            json!({"requestRetrys":1}));
        let before = harness.messages();
        let execution = send(&mut harness).await;
        assert_eq!(phase(&execution), Phase::Failed, "{model}: {execution:?}");
        assert!(server.requests().is_empty(), "{model}");
        assert_eq!(shown(&execution), ("type".into(), None, None, message.into()), "{model}");
        assert_eq!(harness.messages(), before, "{model}");
    }
}

const HORDE_KEY: &str = "synthetic-horde-header-e8f4";

fn horde_harness() -> Harness {
    text_harness(json!({"aiModel":"horde:::koboldcpp/Synth-7B","instructChatTemplate":"chatml","maxResponse":300,
        "temperature":80,"top_k":40,"top_p":0.9}), json!({"useStreaming":true,"requestRetrys":1,"hordeConfig":{"apiKey":HORDE_KEY}}))
}

fn horde_case(id: &str) -> (Vec<Reply>, Value) {
    let (definitions, oracle) = super::buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/providers/horde/responses.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/providers/horde/responses.expected.json"),
    );
    let index = definitions["cases"].as_array().unwrap().iter().position(|case| case["id"] == id).unwrap();
    assert_eq!(oracle["cases"][index]["id"], id);
    let replies = definitions["cases"][index]["replies"].as_array().unwrap().iter().map(|row| {
        let status = match row["status"].as_u64().unwrap_or(200) { 202 => "202 Accepted", 200 => "200 OK", _ => panic!("{id}") };
        Reply::Respond { status, body: row["json"].to_string().into_bytes() }
    }).collect();
    (replies, oracle["cases"][index]["result"].clone())
}

fn assert_horde_wire(requests: &[loopback::Request], oracle: &Value) {
    let expected = oracle["requests"].as_array().unwrap();
    assert_eq!(requests.len(), expected.len());
    for (request, row) in requests.iter().zip(expected) {
        assert_eq!(request.method, row["method"]);
        assert_eq!(format!("https://stablehorde.net{}", request.path), row["url"]);
        if request.method == "POST" {
            assert_eq!(request.header("apikey"), Some(HORDE_KEY));
            assert_eq!(request.header("content-type"), Some("application/json"));
            assert_eq!(request.header("origin"), None);
            assert!(request.header("user-agent").unwrap().starts_with("tauri-plugin-http/"));
            // The owner fixture has its own conversation and private key.
            let sent = body(request);
            let prompt = sent["prompt"].as_str().unwrap();
            assert!(prompt.starts_with("<|im_start|>user\nsystem: Synthetic main."), "{prompt}");
            assert!(prompt.contains("<|im_start|>user\nSecond question."), "{prompt}");
            let mut expected: Value = serde_json::from_str(row["body"].as_str().unwrap()).unwrap();
            expected["prompt"] = sent["prompt"].clone();
            assert_eq!(sent, expected);
        } else {
            assert!(request.body.is_empty());
            assert_eq!(request.header("apikey"), None);
        }
    }
}

#[tokio::test]
async fn horde_retries_a_rejected_create_then_polls_one_job_until_it_has_a_generation() {
    let (mut replies, rejected) = horde_case("create-200-rejected");
    let (polls, oracle) = horde_case("done-empty-generations-polls");
    replies.extend(polls);
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_horde_test_origin(&server.origin);
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 2);
    let requests = server.requests();
    assert_horde_wire(&requests[..1], &rejected);
    assert_horde_wire(&requests[1..], &oracle);
    assert_eq!(stored_reply(&harness, &before), (oracle["outcome"]["result"].clone(), oracle["model"]["id"].clone()));
    assert!(!journal(&harness.store).contains(HORDE_KEY));
}

#[tokio::test]
async fn horde_impossible_job_deletes_without_waiting_or_retrying() {
    let (mut replies, oracle) = horde_case("not-possible-with-message");
    replies.push(Reply::HoldHeaders);
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_horde_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(shown(&execution).3, oracle["outcome"]["result"]);
    while server.requests().len() < 3 { server.seen().await; }
    assert_horde_wire(&server.requests(), &oracle);
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn horde_invalid_job_id_is_terminal_after_create() {
    let (replies, _) = horde_case("id-form-declines");
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_horde_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(server.requests().len(), 1);
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn horde_stop_during_poll_delay_sends_neither_a_poll_nor_a_delete() {
    let (replies, _) = horde_case("done-first-poll");
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    let waiting = ready.set_horde_test_origin(&server.origin);
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    tokio::time::timeout(std::time::Duration::from_secs(30), waiting.notified()).await.unwrap();
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    assert_eq!(server.requests().len(), 1);
    assert_eq!(harness.messages(), before);
}
