use super::*;
use crate::native_generation::{
    ollama_decode::{tests as wire, CancelOrigin, Cancellation, Coding},
    ollama_transport::{ConsumerStop, OfferResult, Settlement, Snapshot},
    ollama_transport_tests::generation::loopback::{respond, serve, End, Reply, Server},
    owner::OwnerLimits,
};
use async_trait::async_trait;
use risunest_ir::{chat::Role, provider::{HttpMethod, HttpRequestSpec, ResponseKind}, Value};
use risunest_providers::catalog::{describe, Source};
use risunest_providers::openai_compatible::project::project;
use serde_json::{json, Value as Json};
use std::sync::Arc;

pub(in crate::native_generation) const KEY: &str = "sk-synthetic-oracle-proxy-key-7f3a";
const HEADER_SECRET: &str = "synthetic-header-secret";
const CONTENT_TYPE_SECRET: &str = "synthetic-content-type-secret";
const URL_SECRET: &str = "synthetic-private-path";
const PATH: &str = "/v1/chat/completions";

struct TestSource(Value);

impl Source for TestSource {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.object()?.iter().find(|(name, _)| name.as_unicode() == Some(key)).map(|(_, value)| value)
    }
    fn default(&self, _: &str) -> Option<&Value> { None }
}

pub(in crate::native_generation) fn config(url: &str, extra: Json, budget: &Budget) -> OpenAiConfig {
    let retry_count = extra.get("requestRetrys").map_or(2, |value| u32::try_from(value.as_u64().unwrap()).unwrap());
    let mut settings = json!({
        "aiModel": "reverse_proxy",
        "customAPIFormat": 0,
        "customProxyRequestModel": "synthetic-proxy-model",
        "forceReplaceUrl": url,
        "proxyKey": KEY,
        "newOAIHandle": true,
        "maxResponse": 128,
        "temperature": 70,
        "top_p": 0.9,
        "frequencyPenalty": 20,
        "PresensePenalty": 30,
        "repetition_penalty": 1.1,
        "min_p": 0.05,
        "top_a": 0.1,
        "top_k": 40,
        "thinkingTokens": 256,
    });
    settings.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let source = TestSource(json::parse_json(&settings.to_string(), budget).unwrap());
    let ai_model = Text::from_str("reverse_proxy", budget).unwrap();
    let mode = Text::from_str("model", budget).unwrap();
    let projected = project(&source, describe(&ai_model, &source, budget).unwrap(), &mode, budget).unwrap();
    OpenAiConfig::new(projected, retry_count)
}

pub(in crate::native_generation) fn messages(budget: &Budget) -> Vec<PromptMessage> {
    [
        (Role::System, "Synthetic main.\n\nSynthetic description.\n\nSynthetic persona."),
        (Role::Assistant, "Synthetic greeting."),
        (Role::User, "First question."),
        (Role::Assistant, "First answer."),
        (Role::User, "Second question."),
    ].into_iter().map(|(role, text)| PromptMessage::new(role, Text::from_str(text, budget).unwrap())).collect()
}

pub(in crate::native_generation) fn completion() -> Vec<u8> {
    br#"{"choices":[{"message":{"role":"assistant","content":"Synthetic reply."}}]}"#.to_vec()
}

fn oracle(which: &str, id: &str) -> Json {
    let fixture = match which {
        "send" => include_str!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
        "owner-response" => include_str!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/owner-response.expected.json"),
        _ => panic!("unknown OpenAI oracle"),
    };
    let fixture: Json = serde_json::from_str(fixture).unwrap();
    let record = fixture["cases"].as_array().unwrap().iter().find(|record| record["id"] == id).expect("oracle case");
    record["result"].clone()
}

#[derive(Default)]
struct Sink(Vec<Arc<Snapshot>>);

#[async_trait]
impl OutputSink for Sink {
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        self.0.push(snapshot);
        OfferResult::Accepted
    }
}

fn reply(status: &str, text: Vec<u8>) -> Reply {
    respond(status, &[("Content-Type", "application/json")], vec![text], End::Finish)
}

async fn run(server: &Server, extra: Json) -> (Outcome, Sink) {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(&format!("{}{PATH}", server.origin), extra, &context.budget);
    let mut sink = Sink::default();
    let outcome = generate(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
    (outcome, sink)
}

fn text_value(value: &Value) -> Option<&str> {
    match value { Value::Text(value) => value.as_unicode(), _ => None }
}

fn failure(outcome: &Outcome) -> (&str, Option<u16>, Option<&str>, String) {
    let Settlement::Failed(Failure::Provider { category, status, message, prefix, .. }) = &outcome.settlement
        else { panic!("expected provider failure: {outcome:?}") };
    assert!(outcome.last_accepted.is_none() && outcome.in_flight.is_none());
    (*category, *status, *prefix, String::from_utf16_lossy(message.as_deref().unwrap_or(&[])))
}

#[tokio::test]
async fn request_matches_the_p3_wire_capture_and_decodes_gzip() {
    let compressed = wire::encode(Coding::Gzip, &completion());
    let server = serve(|_, _| vec![respond("200 OK",
        &[("Content-Type", "application/json"), ("Content-Encoding", "gzip")], vec![compressed], End::Finish)]).await;
    let (outcome, sink) = run(&server, json!({})).await;
    assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    assert_eq!(sink.0.len(), 1);
    assert!(sink.0[0].buffered);
    let expected = oracle("send", "sampling-values");
    assert_eq!(text_value(&sink.0[0].value), expected["output"]["text"].as_str());
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    let expected = &expected["wire"];
    assert_eq!(Some(request.method.as_str()), expected["method"].as_str());
    assert_eq!(Some(request.path.as_str()), expected["path"].as_str());
    assert_eq!(request.body, expected["body"].as_str().unwrap().as_bytes());
    for pair in expected["headers"].as_array().unwrap() {
        assert_eq!(request.header(pair[0].as_str().unwrap()), pair[1].as_str());
    }
    assert_eq!(request.header("user-agent"), Some("tauri-plugin-http/2.8.0"));
    assert_eq!(request.header("accept"), Some("*/*"));
    assert_eq!(request.header("accept-encoding"), Some("gzip"));
    assert_eq!(request.header("origin"), None);
}

#[tokio::test]
async fn exchange_keeps_arbitrary_p3_headers_and_body_bytes() {
    let expected = oracle("send", "additional-params");
    let expected = &expected["wire"];
    let server = serve(|_, _| vec![reply("200 OK", completion())]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let mut headers: Vec<(String, String)> = serde_json::from_value(expected["headers"].clone()).unwrap();
    headers.extend([
        ("X-Case-Synthetic".into(), " first ".into()),
        ("x-case-synthetic".into(), "second".into()),
        ("Set-Cookie".into(), "first=one".into()),
        ("set-cookie".into(), "second=two".into()),
    ]);
    let spec = HttpRequestSpec {
        method: HttpMethod::Post,
        url: format!("{}{}", server.origin, expected["path"].as_str().unwrap()),
        headers,
        body: expected["body"].as_str().unwrap().as_bytes().to_vec(),
        response: ResponseKind::Buffered,
    };
    let opened = http::exchange(spec, limits.transport, &context, "native-generation-openai").await.unwrap();
    assert!(matches!(http::read_buffered(opened, limits.transport, &context).await.unwrap(), BufferedResponse::Json { status: 200, .. }));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    for pair in expected["headers"].as_array().unwrap() {
        assert_eq!(request.header(pair[0].as_str().unwrap()), pair[1].as_str());
    }
    assert_eq!(request.body, expected["body"].as_str().unwrap().as_bytes());
    let received = |name: &str| request.headers.iter().filter(|(field, _)| field == name).map(|(_, value)| value.as_str()).collect::<Vec<_>>();
    assert_eq!(received("x-case-synthetic"), ["first, second"]);
    assert_eq!(received("set-cookie"), ["first=one", "second=two"]);
}

#[tokio::test]
async fn provider_json_failures_keep_the_p3_message_status_and_prefix() {
    for (id, status, code, category, body) in [
        ("http-400-error-message", "400 Bad Request", 400, "http", r#"{"error":{"message":"Synthetic bad request."}}"#),
        ("reply-empty-choices", "200 OK", 200, "decode", r#"{"id":"chatcmpl-fixture","object":"chat.completion","choices":[]}"#),
        ("http-500-json-without-message", "500 Internal Server Error", 500, "http", r#"{"error":{"code":"synthetic_failure"},"detail":"Synthetic detail."}"#),
    ] {
        let server = serve(|_, _| vec![reply(status, body.as_bytes().to_vec())]).await;
        let (outcome, sink) = run(&server, json!({})).await;
        let expected = oracle("owner-response", id);
        let expected = &expected["alerts"][0];
        let actual = failure(&outcome);
        assert_eq!((actual.0, actual.1, actual.2, Some(actual.3.as_str())),
            (category, Some(code), expected["prefix"].as_str(), expected["rest"].as_str()), "{id}");
        assert!(sink.0.is_empty(), "{id}");
        assert_eq!(server.requests().len(), 1, "{id}");
    }
}

#[tokio::test]
async fn invalid_json_and_dropped_connection_show_bounded_native_diagnostics() {
    let server = serve(|_, _| vec![respond("500 Internal Server Error", &[],
        vec![format!("Internal server failure: {}", "x".repeat(1000)).into_bytes()], End::Finish)]).await;
    let (outcome, sink) = run(&server, json!({})).await;
    let (category, status, prefix, message) = failure(&outcome);
    assert_eq!((category, status, prefix), ("decode", Some(500), Some("httpError")));
    let message: String = serde_json::from_str(&message).unwrap();
    let sample = message.strip_prefix("HTTP 500 returned invalid JSON: ").unwrap();
    assert_eq!(sample.encode_utf16().count(), 200);
    assert!(sample.starts_with("Internal server failure: "));
    assert!(sink.0.is_empty());

    for invalid in [Reply::Close, reply("700 Invalid HTTP Status", completion())] {
        let server = serve(|_, _| vec![invalid]).await;
        let (outcome, sink) = run(&server, json!({})).await;
        assert_eq!(failure(&outcome), ("network", None, Some("httpError"), r#""HTTP request failed""#.into()));
        assert_eq!(server.requests().len(), 1);
        assert!(sink.0.is_empty());
    }
}

#[tokio::test]
async fn a_redirect_to_a_different_loopback_port_loses_authorization() {
    let destination = serve(|_, _| vec![reply("200 OK", completion())]).await;
    let location = format!("{}/redirected", destination.origin);
    let origin = serve(|_, _| vec![respond("307 Temporary Redirect", &[("Location", &location)], Vec::new(), End::Finish)]).await;
    let (outcome, _) = run(&origin, json!({
        "additionalParams": [["header::X-Synthetic", HEADER_SECRET], ["header::User-Agent", "Synthetic/Test"]]
    })).await;
    assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    let before = origin.requests();
    let after = destination.requests();
    assert_eq!((before.len(), after.len()), (1, 1));
    assert_eq!(before[0].header("authorization"), Some(format!("Bearer {KEY}").as_str()));
    assert_eq!(after[0].header("authorization"), None);
    assert_eq!((after[0].method.as_str(), after[0].path.as_str()), ("POST", "/redirected"));
    assert_eq!(after[0].body, before[0].body);
    assert_eq!(after[0].header("x-synthetic"), Some(HEADER_SECRET));
    assert_eq!(after[0].header("user-agent"), Some("Synthetic/Test"));
}

#[tokio::test]
async fn cancel_drops_the_held_http_request_before_the_server_replies() {
    let server = serve(|_, _| vec![Reply::HoldHeaders]).await;
    let cancel = Cancellation::new();
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, cancel.clone()).unwrap();
    let config = config(&format!("{}{PATH}", server.origin), json!({}), &context.budget);
    let task = tokio::spawn(async move {
        let mut sink = Sink::default();
        let outcome = generate(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
        (outcome, sink)
    });
    server.seen().await;
    cancel.cancel();
    server.client_closed().await;
    let (outcome, sink) = task.await.unwrap();
    assert!(matches!(outcome.settlement, Settlement::Cancelled(CancelOrigin::Caller)), "{outcome:?}");
    assert!(sink.0.is_empty() && outcome.last_accepted.is_none() && outcome.in_flight.is_none());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn buffered_body_cancellation_drops_the_connection() {
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
        vec![br#"{"choices":"#.to_vec()], End::Hold)]).await;
    let limits = OwnerLimits::production();
    let cancel = Cancellation::new();
    let context = TransportContext::new(limits.compat, cancel.clone()).unwrap();
    let config = config(&format!("{}{PATH}", server.origin), json!({}), &context.budget);
    let spec = build(messages(&context.budget), &config, &context.budget).unwrap().spec;
    let response = http::exchange(spec, limits.transport, &context, "native-generation-openai").await.unwrap();
    let read = http::read_buffered(response, limits.transport, &context);
    tokio::pin!(read);
    tokio::select! { biased;
        _ = &mut read => panic!("the fixture holds the buffered response"),
        _ = async { cancel.cancel(); } => (),
    }
    assert!(matches!(read.await, Err(Failure::Cancelled)));
    server.client_closed().await;
}

#[tokio::test]
async fn request_and_decoded_body_limits_stop_without_an_offer() {
    let server = serve(|_, _| vec![reply("200 OK", completion())]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(&format!("{}{PATH}", server.origin), json!({}), &context.budget);
    let mut small = limits.transport;
    small.max_request_bytes = 32;
    let outcome = generate(messages(&context.budget), &config, small, &context, &mut Sink::default()).await;
    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Limit("request-body-bytes"))));
    assert!(server.requests().is_empty());

    let compressed = wire::encode(Coding::Gzip, &completion());
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Encoding", "gzip")], vec![compressed], End::Finish)]).await;
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = self::config(&format!("{}{PATH}", server.origin), json!({}), &context.budget);
    let mut small = limits.transport;
    small.decode.max_layer_decoded_bytes = 16;
    small.decode.max_total_decoded_bytes = 16;
    let mut sink = Sink::default();
    let outcome = generate(messages(&context.budget), &config, small, &context, &mut sink).await;
    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Limit(_))), "{outcome:?}");
    assert!(sink.0.is_empty());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn secrets_are_scrubbed_from_each_provider_diagnostic_and_debug_carrier() {
    let status = "401 Unauthorized";
    let escaped = r#"synthetic"header-secret"#;
    let override_token = "synthetic-bearer-override";
    let reply_body = json!({ "error": { "message": format!("Incorrect API key: Bearer {KEY}; header: {HEADER_SECRET}; override: {override_token}; short: none") } });
    let dump = json!({ "error": { "code": "denied" }, "detail": format!("{KEY}; {escaped}; {CONTENT_TYPE_SECRET}") });
    let (server, actual) = {
        let server = serve(|_, _| vec![reply(status, reply_body.to_string().into_bytes())]).await;
        let (outcome, _) = run(&server, json!({
            "proxyKey": format!("{KEY}\t  "),
            "additionalParams": [["header::X-Synthetic", format!("  {HEADER_SECRET}\t")], ["header::X-Placeholder", "none"],
                ["header::authorization", format!("Bearer {override_token}")]],
        })).await;
        (server, failure(&outcome).3)
    };
    assert_eq!(actual, "Incorrect API key: Bearer [redacted]; header: [redacted]; override: [redacted]; short: none");
    let requests = server.requests();
    assert_eq!(requests[0].header("x-synthetic"), Some(HEADER_SECRET));
    assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {KEY}, Bearer {override_token}").as_str()));

    let server = serve(|_, _| vec![reply(status, dump.to_string().into_bytes())]).await;
    let (outcome, _) = run(&server, json!({
        "additionalParams": [["header::X-Synthetic", escaped], ["header::Content-Type", CONTENT_TYPE_SECRET]]
    })).await;
    let (_, _, _, message) = failure(&outcome);
    let dump: Json = serde_json::from_str(&message).unwrap();
    assert_eq!(dump["detail"], "[redacted]; [redacted]; [redacted]");

    let server = serve(|_, _| vec![respond("500 Internal Server Error", &[],
        vec![format!("{}{}", "x".repeat(195), KEY).into_bytes()], End::Finish)]).await;
    let (outcome, _) = run(&server, json!({})).await;
    let (_, _, _, message) = failure(&outcome);
    let message: String = serde_json::from_str(&message).unwrap();
    assert!(!message.contains(&KEY[..5]), "the body sample must not end inside a credential");

    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(&format!("{}/{URL_SECRET}", server.origin), json!({
        "additionalParams": [["header::X-Synthetic", HEADER_SECRET], ["header::Content-Type", CONTENT_TYPE_SECRET]]
    }), &context.budget);
    let built = build(messages(&context.budget), &config, &context.budget).unwrap();
    for debug in [
        format!("{config:?}"), format!("{:?}", config.projected), format!("{built:?}"), format!("{:?}", built.spec),
    ] {
        for secret in [KEY, HEADER_SECRET, CONTENT_TYPE_SECRET, URL_SECRET] { assert!(!debug.contains(secret)); }
    }
}
