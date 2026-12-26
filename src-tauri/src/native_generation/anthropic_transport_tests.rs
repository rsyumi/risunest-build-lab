use super::*;
use crate::native_generation::{
    ollama_decode::{CancelOrigin, Cancellation},
    ollama_transport::{ConsumerStop, OfferResult, Settlement, Snapshot},
    ollama_transport_tests::generation::loopback::{respond, serve, End, Reply, Server},
    owner::OwnerLimits,
};
use async_trait::async_trait;
use risunest_ir::{chat::Role, json, Value};
use risunest_providers::{anthropic::project::project, catalog::Source};
use serde_json::{json, Value as Json};
use std::sync::Arc;

pub(in crate::native_generation) const KEY: &str = "synthetic-an3-key-claude";
pub(in crate::native_generation) const PROXY_KEY: &str = "synthetic-an3-key-proxy";
const PATH: &str = "/v1/messages";

pub(in crate::native_generation) struct TestSource(pub(in crate::native_generation) Value);

impl Source for TestSource {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.object()?.iter().find(|(name, _)| name.as_unicode() == Some(key)).map(|(_, value)| value)
    }
    fn default(&self, _: &str) -> Option<&Value> { None }
}

pub(in crate::native_generation) fn config(url: String, extra: Json, budget: &Budget) -> AnthropicConfig {
    let mut settings = json!({
        "aiModel": "claude-sonnet-4-6",
        "claudeAPIKey": KEY,
        "maxResponse": 1000,
        "temperature": 100,
        "top_p": 1,
        "top_k": 0,
        "frequencyPenalty": 70,
        "PresensePenalty": 70,
        "thinkingTokens": null,
        "thinkingType": "budget",
    });
    settings.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let source = TestSource(json::parse_json(&settings.to_string(), budget).unwrap());
    let projected = project(&source, budget).unwrap();
    let direct = !projected.ai_model.equals_ascii(b"reverse_proxy");
    let config = AnthropicConfig::new(projected, None);
    if direct {
        assert!(url.starts_with("http://127.0.0.1:"));
        config.at_direct_test_url(url)
    } else { config }
}

pub(in crate::native_generation) fn messages(budget: &Budget) -> Vec<PromptMessage> {
    [
        (Role::System, "Synthetic main."),
        (Role::System, "Synthetic description."),
        (Role::System, "Synthetic persona."),
        (Role::System, "[Start a new chat]"),
        (Role::Assistant, "Synthetic greeting."),
        (Role::User, "First question."),
        (Role::Assistant, "First answer."),
        (Role::User, "Second question."),
    ].into_iter().map(|(role, text)| PromptMessage::new(role, Text::from_str(text, budget).unwrap())).collect()
}

pub(in crate::native_generation) fn messages_with_image(budget: &Budget) -> Vec<PromptMessage> {
    let image = json::parse_json(r#"{"type":"image","base64":"data:image/png;base64,QUJD"}"#, budget).unwrap();
    let mut chat = messages(budget);
    chat.last_mut().unwrap().multimodals = Some(vec![risunest_ir::chat::Multimodal::from_value(image, budget).unwrap()]);
    chat
}

pub(in crate::native_generation) fn oracle_file(bytes: &str, id: &str) -> Json {
    let records: Json = serde_json::from_str(bytes).unwrap();
    records["cases"].as_array().unwrap().iter().find(|record| record["id"] == id).expect("oracle case").clone()
}

const SEND: &str = include_str!("../../../tests/fixtures/rust-core/native-generation/anthropic/send.expected.json");
// The capture records the shipped template's digest. Read the cards from the shipped preset.
pub(in crate::native_generation) fn shipped_oai2_template(recorded: &Json) -> Json {
    use sha2::{Digest, Sha256};
    let source = include_str!("../../../src/ts/process/templates/templates.ts");
    let oai2 = source.split_once(r#""OAI2":"#).unwrap().1;
    let template = oai2.split_once(r#""promptTemplate":"#).unwrap().1;
    let array = regex::Regex::new(r"(?s)^\s*(\[.*?\r?\n    \])").unwrap().captures(template).unwrap();
    let stripped = regex::Regex::new(r",(\r?\n\s*[}\]])").unwrap().replace_all(&array[1], "$1");
    let template: Json = serde_json::from_str(&stripped).unwrap();
    let bytes = serde_json::to_vec(&template).unwrap();
    assert_eq!(Some(bytes.len() as u64), recorded["bytes"].as_u64());
    assert_eq!(hex::encode(Sha256::digest(&bytes)), recorded["sha256"]);
    template
}

pub(in crate::native_generation) const OWNER: &str = include_str!("../../../tests/fixtures/rust-core/native-generation/anthropic/owner-response.expected.json");
pub(in crate::native_generation) const OWNER_CASES: &str = include_str!("../../../tests/fixtures/rust-core/native-generation/anthropic/owner-response.cases.json");

#[derive(Default)]
pub(in crate::native_generation) struct Sink(Vec<Arc<Snapshot>>, Option<tokio::time::Instant>);

#[async_trait]
impl OutputSink for Sink {
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        self.0.push(snapshot);
        OfferResult::Accepted
    }
    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { self.1 }
}

fn reply(status: &str, body: impl AsRef<[u8]>) -> Reply {
    respond(status, &[("Content-Type", "application/json")], vec![body.as_ref().to_vec()], End::Finish)
}

pub(in crate::native_generation) fn completion(text: &str) -> Json {
    json!({"content": [{"type": "text", "text": text}]})
}

async fn run(server: &Server, extra: Json) -> (Outcome, bool, Sink) {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(format!("{}{PATH}", server.origin), extra, &context.budget);
    let mut sink = Sink::default();
    let (outcome, overloaded) = generate(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
    (outcome, overloaded, sink)
}

async fn run_streamed(server: &Server, extra: Json) -> (Outcome, bool, bool, Sink) {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(format!("{}{PATH}", server.origin), extra, &context.budget).with_streaming(true);
    let mut sink = Sink::default();
    let (outcome, overloaded, allow_retry) = generate_streamed(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
    (outcome, overloaded, allow_retry, sink)
}

fn event(event: Json) -> Vec<u8> { format!("data: {event}\n\n").into_bytes() }

// The display can wake before its timer. Hold the connection open after one event so only
// readiness can release the preview. Stop then waits for the text, whose request has to end before it is offered.
pub(in crate::native_generation) async fn assert_stalled_preview(frame: Json,
    send: impl AsyncFnOnce(&str, &TransportContext, TransportLimits, &mut dyn OutputSink) -> Outcome) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct Display<'a> {
        ready: Arc<AtomicBool>,
        cancel: Cancellation,
        server: &'a Server,
        previews: Vec<Arc<Snapshot>>,
    }

    #[async_trait]
    impl OutputSink for Display<'_> {
        fn stream_ready_at(&self) -> Option<tokio::time::Instant> {
            Some(tokio::time::Instant::now() + Duration::from_secs(60))
        }
        fn stream_ready(&self) -> Option<transport::StreamReady> {
            let ready = self.ready.clone();
            Some(Box::pin(async move {
                tokio::task::yield_now().await;
                ready.store(true, Ordering::Release);
            }))
        }
        // No read waits for the first offer, so the same text has to be offered again although the provider says nothing more.
        fn stream_kept(&self) -> bool { self.previews.len() < 3 }
        fn stream_stopping(&self) -> bool { self.previews.len() == 2 }
        async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
        async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
            assert!(self.ready.swap(false, Ordering::AcqRel), "preview arrived before the display was ready");
            if self.stream_stopping() {
                self.server.client_closed().await;
                self.cancel.cancel_as(CancelOrigin::Caller);
            }
            self.previews.push(snapshot);
            OfferResult::Observed
        }
    }

    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "text/event-stream")], vec![event(frame)], End::Hold)]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let mut sink = Display { ready: Arc::default(), cancel: context.cancel.clone(), server: &server, previews: Vec::new() };
    let outcome = tokio::time::timeout(Duration::from_secs(10), send(&server.origin, &context, limits.transport, &mut sink))
        .await.expect("a stalled stream held a ready preview");
    assert!(matches!(outcome.settlement, Settlement::Cancelled(_)), "{outcome:?}");
    assert_eq!(sink.previews.len(), 3);
    assert!(outcome.last_accepted.is_none());
    for preview in sink.previews {
        assert!(!preview.terminal && !preview.buffered);
        let Value::Text(text) = &preview.value else { panic!("expected preview text"); };
        assert_eq!(text.as_unicode(), Some("Partial"));
    }
}

#[tokio::test]
async fn stream_ready_releases_stalled_anthropic_preview() {
    let frame = json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"Partial"}});
    assert_stalled_preview(frame, async |origin, context, limits, sink| {
        let config = config(format!("{origin}{PATH}"), json!({}), &context.budget).with_streaming(true);
        generate_streamed(messages(&context.budget), &config, limits, context, sink).await.0
    }).await;
}

#[tokio::test]
async fn streamed_anthropic_uses_status_and_decodes_split_thinking_without_leaking_auth() {
    let thought = event(json!({"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"합성🐿️"}}));
    let split = thought.windows(4).position(|bytes| bytes == "🐿".as_bytes()).unwrap() + 1;
    for proxy in [false, true] {
        let key = if proxy { PROXY_KEY } else { KEY };
        let tail = event(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":format!("development {key} 끝")}}));
        let parts = vec![thought[..split].to_vec(), thought[split..].to_vec(), tail];
        let headers: &[(&str, &str)] = if proxy { &[("Content-Type", "application/json")] } else { &[] };
        let server = serve(|_, _| vec![respond("200 OK", headers, parts, End::Finish)]).await;
        let extra = if proxy { json!({"aiModel":"reverse_proxy","customAPIFormat":2,"customProxyRequestModel":"synthetic-proxy-claude",
            "forceReplaceUrl":format!("{}{PATH}", server.origin),"proxyKey":PROXY_KEY,"additionalParams":[["header::X-Trace", "development"]]}) }
            else { json!({"additionalParams":[["header::X-Trace", "development"]],"applyAdditionalParamsToAll":true}) };
        let (outcome, overload, allow_retry, sink) = run_streamed(&server, extra).await;
        assert!(matches!(outcome.settlement, Settlement::Normal) && !overload && !allow_retry, "{outcome:?}");
        let terminal = sink.0.last().unwrap();
        assert!(terminal.terminal && !terminal.buffered);
        let Value::Text(text) = &terminal.value else { panic!("expected terminal text"); };
        assert_eq!(text.as_unicode(), Some("<Thoughts>\n합성🐿️</Thoughts>\n\ndevelopment [redacted] 끝"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", PATH));
        assert_eq!(request.header("x-api-key"), Some(key));
        assert_eq!(request.header("x-trace"), Some("development"));
        assert_eq!(serde_json::from_slice::<Json>(&request.body).unwrap()["stream"], true);
    }
}

#[tokio::test]
async fn streamed_anthropic_distinguishes_silence_from_an_empty_delta() {
    let empty = event(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":""}}));
    for (parts, updated) in [(Vec::new(), false), (vec![empty], true)] {
        let server = serve(|_, _| vec![respond("200 OK", &[], parts, End::Finish)]).await;
        let (outcome, _, _, sink) = run_streamed(&server, json!({})).await;
        assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
        let terminal = sink.0.last().unwrap();
        assert!(terminal.terminal);
        assert_eq!(terminal.terminal_repeat, updated);
        if updated {
            assert!(matches!(&terminal.value, Value::Text(text) if text.as_unicode() == Some("")));
        } else {
            assert!(matches!(&terminal.value, Value::Undefined));
        }
    }
}

#[tokio::test]
async fn streamed_anthropic_retry_requires_the_entire_rejected_response() {
    let server = serve(|_, _| vec![reply("529 Overloaded", format!("Synthetic overloaded {KEY}"))]).await;
    let (outcome, overload, allow_retry, sink) = run_streamed(&server, json!({"antiServerOverloads":true})).await;
    assert!(!overload && allow_retry && sink.0.is_empty());
    assert_eq!(failure(&outcome), ("http", Some(529), Some("stream-rejected"), "Synthetic overloaded [redacted]".into()));

    for status in ["200 OK", "529 Overloaded"] {
        let server = serve(|_, _| vec![respond(status, &[], Vec::new(), End::Reset)]).await;
        let (outcome, overload, allow_retry, sink) = run_streamed(&server, json!({"antiServerOverloads":true})).await;
        assert!(!overload && !allow_retry && sink.0.is_empty());
        assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Provider { stage: Stage::Body, .. })));
        assert_eq!(server.requests().len(), 1);
    }
}

fn stream_texts(sink: &Sink) -> Vec<&str> {
    sink.0.iter().map(|shown| {
        let Value::Text(text) = &shown.value else { panic!("expected a text snapshot") };
        text.as_unicode().unwrap()
    }).collect()
}

#[tokio::test]
async fn streamed_anthropic_overload_is_requested_again_or_shown() {
    let delta = |text: &str| event(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}}));
    let overload = event(json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}));
    // One chunk for each reply, since a read can join chunks that arrive together.
    let stream = |part: Vec<u8>| respond("200 OK", &[], vec![part], End::Finish);
    let on = json!({"antiServerOverloads":true,"requestRetrys":0.5});
    let first = || stream([delta("Dropped."), overload.clone(), delta(" Late.")].concat());
    for (settings, replies, requests, shown) in [
        (on.clone(), vec![first(), stream(delta("Second."))], 2,
            vec!["Overload detected, retrying...", "", "Second.", "Second."]),
        (on.clone(), vec![first(), stream(overload.clone())], 2,
            vec!["Overload detected, retrying...", "", "Error:Overloaded", "Error:Overloaded"]),
        (on, vec![first(), reply("529 Overloaded", format!("Busy {KEY}"))], 2,
            vec!["Overload detected, retrying...", "Busy [redacted]"]),
        (json!({"antiServerOverloads":false}), vec![first()], 1,
            vec!["Dropped.Error:Overloaded Late.", "Dropped.Error:Overloaded Late."]),
    ] {
        let server = serve(|_, _| replies).await;
        let (outcome, overloaded, allow_retry, sink) = run_streamed(&server, settings).await;
        assert!(matches!(outcome.settlement, Settlement::Normal) && !overloaded && !allow_retry, "{outcome:?}");
        assert_eq!(stream_texts(&sink), shown);
        assert!(sink.0.last().unwrap().terminal);
        let sent = server.requests();
        assert_eq!(sent.len(), requests);
        assert!(sent.iter().all(|request| request.body == sent[0].body && request.header("x-api-key") == Some(KEY)));
    }
}

#[tokio::test]
async fn streamed_anthropic_flushes_only_prior_partial_text_on_parse_limit() {
    let first = event(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"Synthetic valid partial"}}));
    let longer = event(json!({"type":"content_block_delta","delta":{"type":"text_delta","text":" discarded after limit"}}));
    let server = serve(|_, _| vec![respond("200 OK", &[], vec![first, longer], End::Finish)]).await;
    let mut limits = OwnerLimits::production();
    limits.transport.max_output_value_units = 24;
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(format!("{}{PATH}", server.origin), json!({}), &context.budget).with_streaming(true);
    let mut sink = Sink(Vec::new(), Some(tokio::time::Instant::now() + std::time::Duration::from_secs(30)));
    let (outcome, overload, allow_retry) = generate_streamed(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
    assert!(!overload && !allow_retry);
    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Limit("output-value-units"))));
    assert_eq!(sink.0.len(), 1);
    assert!(!sink.0[0].terminal);
    let Value::Text(partial) = &sink.0[0].value else { panic!("expected valid pending text"); };
    assert_eq!(partial.as_unicode(), Some("Synthetic valid partial"));
    assert_eq!(server.requests().len(), 1);
}

fn result_text(sink: &Sink) -> &str {
    assert_eq!(sink.0.len(), 1);
    assert!(sink.0[0].buffered);
    let Value::Text(text) = &sink.0[0].value else { panic!("expected one text snapshot"); };
    text.as_unicode().unwrap()
}

fn failure(outcome: &Outcome) -> (&str, Option<u16>, Option<&str>, String) {
    let Settlement::Failed(Failure::Provider { category, status, detail, message, prefix, .. }) = &outcome.settlement
        else { panic!("expected provider failure: {outcome:?}") };
    assert_eq!(*prefix, None);
    assert!(outcome.last_accepted.is_none() && outcome.in_flight.is_none());
    (*category, *status, *detail, String::from_utf16_lossy(message.as_deref().unwrap_or(&[])))
}

#[tokio::test]
async fn anthropic_sends_inline_image_before_the_user_text() {
    let server = serve(|_, _| vec![reply("200 OK", completion("Synthetic reply.").to_string())]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(format!("{}{PATH}", server.origin), json!({}), &context.budget);
    let (outcome, _) = generate(messages_with_image(&context.budget), &config, limits.transport, &context, &mut Sink::default()).await;
    assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    let body: Json = serde_json::from_slice(&server.requests()[0].body).unwrap();
    assert_eq!(body["messages"].as_array().unwrap().last().unwrap()["content"], json!([
        {"type":"image","source":{"type":"base64","media_type":"image/png","data":"QUJD"}},
        {"type":"text","text":"Second question."},
    ]));
}

#[tokio::test]
async fn anthropic_wire_matches_the_direct_and_proxy_send_captures() {
    let server = serve(|_, _| (0..4).map(|_| reply("200 OK", completion("Synthetic reply.").to_string())).collect()).await;
    for (id, extra) in [
        ("synthetic-sonnet", json!({})),
        ("empty-key", json!({"claudeAPIKey": "", "usePlainFetch": true})),
        ("reverse-proxy-autofill", json!({"aiModel": "reverse_proxy", "customAPIFormat": 2,
            "customProxyRequestModel": "synthetic-proxy-claude", "forceReplaceUrl": format!("{}/fixture/v1", server.origin),
            "autofillRequestUrl": true, "proxyKey": PROXY_KEY})),
        ("reverse-proxy-no-autofill", json!({"aiModel": "reverse_proxy", "customAPIFormat": 2,
            "customProxyRequestModel": "synthetic-proxy-claude", "forceReplaceUrl": format!("{}/fixture/custom", server.origin),
            "autofillRequestUrl": false, "proxyKey": PROXY_KEY})),
    ] {
        let expected = oracle_file(SEND, id);
        let result = &expected["result"];
        let capture = &result["requests"]["tape"][0];
        let (outcome, overload, sink) = run(&server, extra.clone()).await;
        assert!(matches!(outcome.settlement, Settlement::Normal) && !overload, "{id}: {outcome:?}");
        assert_eq!(Some(result_text(&sink)), result["stored"]["outputs"][0]["text"].as_str(), "{id}");
        let requests = server.requests();
        let request = requests.last().unwrap();
        assert_eq!(Some(request.method.as_str()), capture["method"].as_str(), "{id}");
        assert_eq!(Some(request.path.as_str()), capture["wire"]["path"].as_str(), "{id}");
        assert_eq!(request.body, capture["body"].as_str().unwrap().as_bytes(), "{id}");
        for pair in capture["wire"]["headers"].as_array().unwrap() {
            let name = pair[0].as_str().unwrap();
            let value = match pair[1].as_str() {
                Some("<redacted>") if id.starts_with("reverse-proxy") => PROXY_KEY,
                Some("<redacted>") => KEY,
                value => value.unwrap(),
            };
            assert_eq!(request.header(name), Some(value), "{id} header {name}");
        }
        assert_eq!(request.header("anthropic-dangerous-direct-browser-access"), None, "{id}");
        assert_eq!(request.header("user-agent"), Some("tauri-plugin-http/2.8.0"), "{id}");
        assert_eq!(request.header("accept-encoding"), Some("gzip"), "{id}");
    }
    assert_eq!(server.requests().len(), 4);
}

#[tokio::test]
async fn anthropic_missing_and_null_keys_use_tauri_fetch_header_coercion() {
    let server = serve(|_, _| (0..2).map(|_| reply("401 Unauthorized", br#"{"error":"Missing key."}"#)).collect()).await;
    let url = format!("{}{PATH}", server.origin);
    for (setting, wire) in [("{}", "undefined"), (r#"{"claudeAPIKey":null}"#, "null")] {
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let mut settings: Json = serde_json::from_str(setting).unwrap();
        settings["aiModel"] = json!("claude-sonnet-4-6");
        settings["maxResponse"] = json!(1000);
        settings["thinkingType"] = json!("off");
        let source = TestSource(json::parse_json(&settings.to_string(), &context.budget).unwrap());
        let config = AnthropicConfig::new(project(&source, &context.budget).unwrap(), None).at_direct_test_url(url.clone());
        let mut sink = Sink::default();
        let (outcome, _) = generate(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
        assert_eq!(failure(&outcome), ("http", Some(401), None, r#"{"error":"Missing key."}"#.into()));
        assert_eq!(server.requests().last().unwrap().header("x-api-key"), Some(wire));
    }
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn anthropic_provider_failures_keep_the_capture_text_and_distinguish_overload() {
    for (id, status, category) in [
        ("http-400", "400 Bad Request", "http"),
        ("empty-content", "200 OK", "decode"),
        ("overload-default", "529 Overloaded", "http"),
    ] {
        let case = oracle_file(OWNER_CASES, id);
        let expected = oracle_file(OWNER, id);
        let body = case["replies"][0]["body"].to_string();
        let server = serve(|_, _| vec![reply(status, body)]).await;
        let (outcome, overload, sink) = run(&server, json!({})).await;
        assert_eq!(failure(&outcome), (category, Some(case["replies"][0]["status"].as_u64().unwrap_or(200) as u16),
            None, expected["result"]["alerts"][0]["text"].as_str().unwrap().to_owned()), "{id}");
        assert_eq!(overload, case["overload"].as_bool().unwrap_or(false), "{id}");
        assert!(sink.0.is_empty());
        assert_eq!(server.requests().len(), 1);
    }

    let server = serve(|_, _| vec![reply("200 OK", br#"{"error":{"message":"OVERLOADED"}}"#)]).await;
    let (outcome, overload, _) = run(&server, json!({})).await;
    assert_eq!(failure(&outcome), ("decode", Some(200), None, r#"{"message":"OVERLOADED"}"#.into()));
    assert!(overload);

    let server = serve(|_, _| vec![reply("200 OK", br#"{"content":[],"note":"overload"}"#)]).await;
    let (outcome, overload, _) = run(&server, json!({})).await;
    assert_eq!(failure(&outcome), ("decode", Some(200), None, r#"{"content":[],"note":"overload"}"#.into()));
    assert!(!overload);
}

#[tokio::test]
async fn anthropic_malformed_tool_and_network_failures_have_bounded_typed_diagnostics() {
    let invalid_json = format!("not JSON: {KEY}");
    for (reply, expected, stage, can_retry) in [
        (reply("500 Internal Server Error", invalid_json), ("decode", Some(500), Some("invalid-json"),
            "HTTP 500 returned invalid JSON".to_owned()), Stage::BufferedJson, true),
        (reply("200 OK", br#"{"content":[{"type":"tool_use","name":"unrequested","input":{}}]}"#),
            ("decode", Some(200), Some("unexpected-tool-use"), String::new()), Stage::BufferedJson, false),
        (Reply::Close, ("network", None, None, r#""HTTP request failed""#.to_owned()), Stage::Headers, true),
        (respond("200 OK", &[], vec![br#"{"content":"#.to_vec()], End::Reset),
            ("network", None, None, r#""HTTP request failed""#.to_owned()), Stage::Body, true),
    ] {
        let server = serve(|_, _| vec![reply]).await;
        let (outcome, overload, _) = run(&server, json!({})).await;
        assert_eq!(failure(&outcome), expected);
        assert!(!overload);
        assert!(matches!(&outcome.settlement, Settlement::Failed(failure @ Failure::Provider { stage: at, .. })
            if *at == stage && retryable(failure) == can_retry));
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn anthropic_empty_replacer_input_reports_the_builder_failure_without_a_request() {
    let server = serve(|_, _| vec![]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let url = format!("{}{PATH}", server.origin);
    let direct = config(url.clone(), json!({}), &context.budget);
    let proxy = config(url.clone(), json!({"aiModel": "reverse_proxy", "customAPIFormat": 2, "forceReplaceUrl": url}), &context.budget);
    for (config, category, detail, expected, can_retry) in [
        (&direct, "type", "anthropic-request", "Cannot read properties of undefined (reading 'role')", false),
        (&proxy, "decode", "request-rejected", "No input", true),
    ] {
        let mut sink = Sink::default();
        let (outcome, overload) = generate(Vec::new(), config, limits.transport, &context, &mut sink).await;
        assert_eq!(failure(&outcome), (category, None, Some(detail), expected.to_owned()));
        assert!(!overload && sink.0.is_empty());
        assert!(matches!(&outcome.settlement, Settlement::Failed(failure) if retryable(failure) == can_retry));
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn anthropic_redirect_preserves_the_key_and_body_as_the_tauri_plugin_does() {
    let destination = serve(|_, _| vec![reply("200 OK", completion("Synthetic reply.").to_string())]).await;
    let location = format!("{}/redirected", destination.origin);
    let origin = serve(|_, _| vec![respond("307 Temporary Redirect", &[("Location", &location)], Vec::new(), End::Finish)]).await;
    let (outcome, _, _) = run(&origin, json!({})).await;
    assert!(matches!(outcome.settlement, Settlement::Normal));
    let before = origin.requests();
    let after = destination.requests();
    assert_eq!((before.len(), after.len()), (1, 1));
    assert_eq!(before[0].header("x-api-key"), Some(KEY));
    assert_eq!(after[0].header("x-api-key"), Some(KEY));
    assert_eq!((after[0].method.as_str(), after[0].path.as_str()), ("POST", "/redirected"));
    assert_eq!(after[0].body, before[0].body);
}

#[tokio::test]
async fn anthropic_stop_drops_a_held_exchange_without_publishing() {
    for (bedrock, response) in [(false, Reply::HoldHeaders), (true, Reply::HoldHeaders),
        (false, respond("200 OK", &[], vec![br#"{"content":"#.to_vec()], End::Hold))] {
        let server = serve(|_, _| vec![response]).await;
        let cancel = Cancellation::new();
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, cancel.clone()).unwrap();
        let config = if bedrock {
            let settings = json!({"aiModel": "anthropic.claude-opus-4-6-v1", "maxResponse": 1000,
                "claudeAPIKey": "synthetic-id:synthetic-secret:us-east-1"});
            let source = TestSource(json::parse_json(&settings.to_string(), &context.budget).unwrap());
            let mut config = AnthropicConfig::new(project(&source, &context.budget).unwrap(), None);
            config.set_bedrock_test_origin(&server.origin, 1_767_225_600_000);
            config
        } else { config(format!("{}{PATH}", server.origin), json!({}), &context.budget) };
        let task = tokio::spawn(async move {
            let mut sink = Sink::default();
            let (outcome, _) = generate(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
            (outcome, sink)
        });
        server.seen().await;
        cancel.cancel();
        server.client_closed().await;
        let (outcome, sink) = task.await.unwrap();
        assert!(matches!(outcome.settlement, Settlement::Cancelled(CancelOrigin::Caller)));
        assert!(sink.0.is_empty() && outcome.last_accepted.is_none() && outcome.in_flight.is_none());
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn anthropic_credentials_are_scrubbed_before_diagnostics_and_success_publication() {
    let header = "synthetic-header-secret";
    let server = serve(|_, _| vec![reply("529 Overloaded",
        json!({"error":format!("{KEY} / {header}")}).to_string())]).await;
    let limits = OwnerLimits::production();
    let budget = TransportContext::new(limits.compat, Cancellation::new()).unwrap().budget;
    let extra = json!({"additionalParams": [["header::x-synthetic-secret", header]], "applyAdditionalParamsToAll": true});
    let cfg = config(format!("{}{PATH}", server.origin), extra.clone(), &budget);
    assert!(!format!("{cfg:?}").contains(KEY) && !format!("{cfg:?}").contains(header));
    let (outcome, _, _) = run(&server, extra).await;
    assert_eq!(failure(&outcome), ("http", Some(529), None, r#"{"error":"[redacted] / [redacted]"}"#.into()));

    let text = format!("{} {KEY} application/json", "x".repeat(5000));
    for key in [KEY, "a"] {
        let server = serve(|_, _| vec![reply("200 OK", completion(&text).to_string())]).await;
        let (outcome, _, sink) = run(&server, json!({"claudeAPIKey": key,
            "additionalParams": [["header::accept", "application/json"]], "applyAdditionalParamsToAll": true})).await;
        assert!(matches!(outcome.settlement, Settlement::Normal));
        assert_eq!(result_text(&sink), if key == KEY { text.replace(KEY, "[redacted]") } else { text.clone() });
    }

    let server = serve(|_, _| vec![reply("200 OK", completion(header).to_string())]).await;
    let (outcome, _, sink) = run(&server, json!({
        "claudeAPIKey": "", "additionalParams": [["header::x-api-key", header]], "applyAdditionalParamsToAll": true,
    })).await;
    assert!(matches!(outcome.settlement, Settlement::Normal));
    assert_eq!(server.requests()[0].header("x-api-key"), Some(header));
    assert_eq!(result_text(&sink), "[redacted]");
}
