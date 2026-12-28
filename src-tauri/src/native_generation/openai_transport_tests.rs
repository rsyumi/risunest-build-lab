use super::*;
use crate::native_generation::{
    ollama_decode::{tests as wire, CancelOrigin, Cancellation, Coding},
    ollama_transport::{ConsumerStop, OfferResult, Settlement, Snapshot, StreamDue},
    ollama_transport_tests::generation::loopback::{respond, serve, End, Reply, Server},
    owner::OwnerLimits,
    provider_http::BufferedResponse,
};
use async_trait::async_trait;
use risunest_ir::{chat::Role, provider::{HttpMethod, HttpRequestSpec, ResponseKind}, Value};
use risunest_providers::catalog::{describe, Source};
use risunest_providers::openai_compatible::project::project;
use serde_json::{json, Value as Json};
use std::sync::Arc;

pub(in crate::native_generation) const KEY: &str = "sk-synthetic-oracle-proxy-key-7f3a";
const DIRECT_KEY: &str = "sk-synthetic-openai-direct-key-43a2";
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
    let ai_model = Text::from_str(settings["aiModel"].as_str().unwrap(), budget).unwrap();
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
pub(in crate::native_generation) struct Sink(Vec<Arc<Snapshot>>, Option<usize>);

#[async_trait]
impl OutputSink for Sink {
    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { self.1.map(|_| tokio::time::Instant::now()) }
    async fn stream_due(&mut self, pending: bool) -> StreamDue {
        if !pending || self.1.is_none_or(|previews| self.0.len() >= previews) { std::future::pending::<()>().await; }
        StreamDue::Snapshot
    }
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        let observed = self.1.is_some() && !snapshot.terminal;
        self.0.push(snapshot);
        if observed { OfferResult::Observed } else { OfferResult::Accepted }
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

fn stream_reply(parts: Vec<Vec<u8>>, end: End) -> Reply {
    respond("200 OK", &[("Content-Type", "text/event-stream; charset=utf-8")], parts, end)
}

async fn run_streamed(server: &Server, extra: Json, idle: Option<Duration>) -> (Outcome, bool, Sink) {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(&format!("{}{PATH}", server.origin), extra, &context.budget).with_streaming(true, idle);
    let mut sink = Sink::default();
    let (outcome, allow_retry) = generate_streamed(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
    (outcome, allow_retry, sink)
}

#[tokio::test]
async fn stream_ready_releases_stalled_openai_preview() {
    let frame = json!({"choices":[{"index":0,"delta":{"content":"Partial"}}]});
    crate::native_generation::anthropic_transport::tests::assert_stalled_preview(frame, async |origin, context, limits, sink| {
        let config = config(&format!("{origin}{PATH}"), json!({}), &context.budget).with_streaming(true, None);
        generate_streamed(messages(&context.budget), &config, limits, context, sink).await.0
    }).await;
}

#[tokio::test]
async fn streamed_request_decodes_gzip_and_publishes_cumulative_sse_text() {
    let first = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"합성🐿️\"}}]}\n\n";
    let tail = format!("data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\" {KEY} development 끝\"}}}}]}}\n\ndata: [DONE]\n\n");
    let compressed = wire::encode(Coding::Gzip, format!("{first}{tail}").as_bytes());
    let end = compressed.len() / 2;
    let parts = vec![compressed[..end].to_vec(), compressed[end..].to_vec()];
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "text/event-stream; charset=utf-8"),
        ("Content-Encoding", "gzip")], parts, End::Finish)]).await;
    let extra = json!({"additionalParams": [["header::X-Trace-Mode", "development"]]});
    let (outcome, allow_retry, sink) = run_streamed(&server, extra, None).await;
    assert!(!allow_retry && matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    let terminal = sink.0.last().unwrap();
    assert!(terminal.terminal && !terminal.buffered);
    assert_eq!(text_value(&terminal.value), Some("합성🐿️ [redacted] development 끝"));
    assert!(sink.0[..sink.0.len() - 1].iter().all(|snapshot| !snapshot.terminal && !snapshot.buffered));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    let mut expected: Json = serde_json::from_str(oracle("send", "sampling-values")["wire"]["body"].as_str().unwrap()).unwrap();
    expected["stream"] = json!(true);
    assert_eq!(serde_json::from_slice::<Json>(&request.body).unwrap(), expected);
    assert_eq!(request.path, PATH);
    assert_eq!(request.header("x-trace-mode"), Some("development"));
}

#[tokio::test]
async fn streamed_header_decision_controls_retry_before_any_output() {
    for (status, content_type, category) in [
        ("201 Created", "text/event-stream", "http"),
        ("200 OK", "application/json", "decode"),
        ("200 OK", "TEXT/EVENT-STREAM", "decode"),
    ] {
        let server = serve(|_, _| vec![respond(status, &[("Content-Type", content_type)],
            vec![format!("Synthetic provider failure {KEY}.").into_bytes()], End::Finish)]).await;
        let (outcome, allow_retry, sink) = run_streamed(&server, json!({}), None).await;
        assert!(allow_retry && sink.0.is_empty());
        let rendered = failure(&outcome);
        assert_eq!((rendered.0, rendered.2, rendered.3.as_str()), (category, None, "Synthetic provider failure [redacted]."));
        let Settlement::Failed(error) = &outcome.settlement else { unreachable!() };
        assert!(retryable(error));
        assert_eq!(server.requests().len(), 1);
    }
    let server = serve(|_, _| vec![respond("200 OK", &[], Vec::new(), End::Finish)]).await;
    let (outcome, allow_retry, sink) = run_streamed(&server, json!({}), None).await;
    assert!(!allow_retry && sink.0.is_empty());
    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Provider {
        stage: Stage::Headers, detail: Some("stream-content-type"), ..
    })));

    for reply in [stream_reply(Vec::new(), End::Reset), respond("500 Internal Server Error", &[], Vec::new(), End::Reset)] {
        let server = serve(|_, _| vec![reply]).await;
        let (outcome, allow_retry, sink) = run_streamed(&server, json!({}), None).await;
        assert!(!allow_retry && sink.0.is_empty());
        assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Provider { stage: Stage::Body, .. })));
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn streamed_configured_idle_applies_before_headers_and_during_body() {
    let idle = Some(Duration::from_millis(500));
    let server = serve(|_, _| vec![Reply::HoldHeaders]).await;
    let (outcome, allow_retry, sink) = tokio::time::timeout(Duration::from_secs(10), run_streamed(&server, json!({}), idle)).await.unwrap();
    assert!(!allow_retry && sink.0.is_empty());
    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Provider {
        stage: Stage::Headers, detail: Some("idle-timeout"), ..
    })));
    server.client_closed().await;

    let server = serve(|_, _| vec![stream_reply(vec![br#"data: {"choices":[{"index":0,"delta":{"content":"Synthetic partial."}}]}

"#.to_vec()], End::Hold)]).await;
    let (outcome, allow_retry, sink) = tokio::time::timeout(Duration::from_secs(10), run_streamed(&server, json!({}), idle)).await.unwrap();
    assert!(!allow_retry && matches!(outcome.settlement, Settlement::Failed(Failure::Provider { stage: Stage::Body, .. })));
    let partial = sink.0.last().unwrap();
    assert_eq!(text_value(&partial.value), Some("Synthetic partial."));
    assert!(!partial.terminal);
    assert_eq!(server.requests().len(), 1);
    server.client_closed().await;
}

fn text_value(value: &Value) -> Option<&str> {
    match value { Value::Text(value) => value.as_unicode(), _ => None }
}

const RESPONSES_PATH: &str = "/v1/responses";

fn responses_config(model: &str, streaming: bool, budget: &Budget) -> OpenAiConfig {
    config("https://synthetic-proxy.invalid/ignored", json!({"aiModel":model,"openAIKey":DIRECT_KEY,
        "openAIFlexProcessing":true,"genTime":2,"reasoningEffort":3,"verbosity":0,"maxResponse":64,
        "temperature":37,"top_p":0.72,"applyAdditionalParamsToAll":true,
        "additionalParams":[["store","true"],["input","json::[]"],["header::X-Trace","development"]]}), budget)
        .with_streaming(streaming, None)
}

fn response_frame(value: Json) -> Vec<u8> { format!("data: {value}\r\n\r\n").into_bytes() }

#[tokio::test]
async fn schema_chat_and_streamed_responses_extract_the_selected_field() {
    for (model, path, streaming) in [("gpt41-mini", PATH, false), ("gpt-5-mini-response-api", RESPONSES_PATH, true)] {
        let content = r#"{"answer":"Selected"}"#;
        let server = serve(|_, _| if streaming {
            vec![stream_reply(vec![response_frame(json!({"type":"response.output_text.delta","delta":content})),
                response_frame(json!({"type":"response.completed","response":{"output_text":content,"status":"completed"}}))], End::Finish)]
        } else {
            vec![reply("200 OK", json!({"choices":[{"message":{"role":"assistant","content":content}}]}).to_string().into_bytes())]
        }).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":model, "openAIKey":DIRECT_KEY,
            "jsonSchemaEnabled":true, "strictJsonSchema":false}), budget).with_streaming(streaming, None);
        cfg.set_direct_test_url(format!("{}{path}", server.origin));
        let schema = json!({"type":"object","properties":{"answer":{"type":"string"}}});
        cfg.set_schema(Some(json::parse_json(&schema.to_string(), budget).unwrap()), Some(Text::from_str("answer", budget).unwrap()));
        let mut sink = Sink::default();
        let outcome = if streaming {
            generate_streamed(messages(budget), &cfg, limits.transport, &context, &mut sink).await.0
        } else { generate(messages(budget), &cfg, limits.transport, &context, &mut sink).await };
        assert!(matches!(outcome.settlement, Settlement::Normal), "{model}: {outcome:?}");
        assert_eq!(text_value(&sink.0.last().unwrap().value), Some("Selected"), "{model}");
        let body: Json = serde_json::from_slice(&server.requests()[0].body).unwrap();
        let format = if streaming { &body["text"]["format"] } else { &body["response_format"]["json_schema"] };
        assert_eq!(format["schema"], schema);
        assert_eq!(format["strict"], false);
    }
}

#[tokio::test]
async fn responses_extracts_the_selected_field_before_and_after_a_tool_round() {
    use crate::native_generation::tools::Tools;

    struct Claim;
    impl tool_driver::FollowUps for Claim {
        fn claim(&mut self) -> Pending<'_, Result<bool, Failure>> { Box::pin(async { Ok(true) }) }
    }

    for streaming in [false, true] {
        let answer = |data: Json| if streaming {
            stream_reply(vec![response_frame(json!({"type":"response.completed","response":data}))], End::Finish)
        } else { reply("200 OK", data.to_string().into_bytes()) };
        let server = serve(|_, _| vec![
            answer(json!({"status":"completed","output_text":r#"{"answer":"First"}"#,"output":[
                {"type":"function_call","name":"unknown","call_id":"call_1","arguments":"{}"}]})),
            answer(json!({"status":"completed","output_text":r#"{"answer":"Second"}"#})),
        ]).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":"gpt-5-mini-response-api",
            "openAIKey":DIRECT_KEY,"jsonSchemaEnabled":true}), budget).with_streaming(streaming, None);
        cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
        let schema = json!({"type":"object","properties":{"answer":{"type":"string"}}});
        cfg.set_schema(Some(json::parse_json(&schema.to_string(), budget).unwrap()), Some(Text::from_str("answer", budget).unwrap()));
        let mut session = ToolSession::new(Tools::empty_for_tests(), Box::new(Claim), Arc::default());
        let mut sink = Sink::default();
        let outcome = if streaming {
            generate_streamed_with_tools(messages(budget), &cfg, Some(&mut session), limits.transport, &context, &mut sink).await.0
        } else { generate_with_tools(messages(budget), &cfg, Some(&mut session), limits.transport, &context, &mut sink).await };
        assert!(matches!(outcome.settlement, Settlement::Normal), "{streaming}: {outcome:?}");
        assert_eq!(text_value(&sink.0.last().unwrap().value), Some("First\n\nSecond"), "streaming={streaming}");
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let follow_up: Json = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(follow_up["text"]["format"]["schema"], schema);
        let output = follow_up["input"].as_array().unwrap().last().unwrap();
        assert_eq!(output["type"], "function_call_output");
        assert_eq!(output["call_id"], "call_1");
    }
}

// The reason that counts is that of the answer after the tools, not the `tool_calls` that asked for them.
#[tokio::test]
async fn a_reply_after_a_tool_round_keeps_the_reason_of_its_last_answer() {
    use crate::native_generation::tools::Tools;

    struct Claim;
    impl tool_driver::FollowUps for Claim {
        fn claim(&mut self) -> Pending<'_, Result<bool, Failure>> { Box::pin(async { Ok(true) }) }
    }

    let call = json!([{"index":0,"id":"call_1","type":"function","function":{"name":"unknown","arguments":"{}"}}]);
    let response = |kind: &str, data: Json| response_frame(json!({"type":kind,"response":data}));
    let chat = |field: &str, message: Json, reason: &str| response_frame(json!({"choices":[{"index":0,field:message,"finish_reason":reason}]}));
    let body = |field: &str, message: Json, reason: &str| json!({"choices":[{field:message,"finish_reason":reason}]}).to_string().into_bytes();
    let cases = [
        ("gpt41-mini", PATH, false, reply("200 OK", body("message", json!({"role":"assistant","content":"","tool_calls":call}), "tool_calls")),
            reply("200 OK", body("message", json!({"role":"assistant","content":"Second"}), "length")), "length"),
        ("gpt41-mini", PATH, true, stream_reply(vec![chat("delta", json!({"tool_calls":call}), "tool_calls")], End::Finish),
            stream_reply(vec![chat("delta", json!({"content":"Second"}), "length")], End::Finish), "length"),
        ("gpt-5-mini-response-api", RESPONSES_PATH, true, stream_reply(vec![response("response.completed", json!({"status":"completed","output":[
                {"type":"function_call","name":"unknown","call_id":"call_1","arguments":"{}"}]}))], End::Finish),
            stream_reply(vec![response_frame(json!({"type":"response.output_text.delta","delta":"Second"})),
                response("response.incomplete", json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}))], End::Finish), "max_output_tokens"),
    ];
    for (model, path, streaming, first, second, reason) in cases {
        let server = serve(move |_, _| vec![first, second]).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":model,"openAIKey":DIRECT_KEY}), budget).with_streaming(streaming, None);
        cfg.set_direct_test_url(format!("{}{path}", server.origin));
        let mut session = ToolSession::new(Tools::empty_for_tests(), Box::new(Claim), Arc::default());
        let mut sink = Sink::default();
        let outcome = if streaming {
            generate_streamed_with_tools(messages(budget), &cfg, Some(&mut session), limits.transport, &context, &mut sink).await.0
        } else { generate_with_tools(messages(budget), &cfg, Some(&mut session), limits.transport, &context, &mut sink).await };
        assert!(matches!(outcome.settlement, Settlement::Normal), "{model} {streaming}: {outcome:?}");
        assert_eq!(server.requests().len(), 2, "{model} {streaming}");
        let terminal = sink.0.last().unwrap();
        assert!(text_value(&terminal.value).unwrap().ends_with("Second"), "{model} {streaming}");
        assert_eq!(*terminal.finish, [Some(reason.to_owned())], "{model} {streaming}");
    }
}

#[tokio::test]
async fn responses_silent_stream_publishes_an_empty_reply() {
    let server = serve(|_, _| vec![stream_reply(Vec::new(), End::Finish)]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let mut cfg = responses_config("gpt-5-mini-response-api", true, &context.budget);
    cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
    let mut sink = Sink::default();
    let (outcome, _) = generate_streamed(messages(&context.budget), &cfg, limits.transport, &context, &mut sink).await;
    assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    let [terminal] = sink.0.as_slice() else { panic!("expected one terminal reply") };
    assert!(terminal.terminal && !terminal.terminal_repeat);
    assert_eq!(text_value(&terminal.value), Some(""));
}

#[tokio::test]
async fn a_stream_shows_the_event_that_its_body_ends_in() {
    for responses in [false, true] {
        let delta = |text: &str| response_frame(if responses { json!({"type":"response.output_text.delta","delta":text}) }
            else { json!({"choices":[{"index":0,"delta":{"content":text}}]}) });
        // The body ends right after the data of its last event, without a line end or a blank line.
        let server = serve(|_, _| vec![stream_reply(vec![delta("First."), delta(" Last.").trim_ascii_end().to_vec()], End::Finish)]).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let cfg = if responses {
            let mut cfg = responses_config("gpt-5-mini-response-api", true, &context.budget);
            cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
            cfg
        } else { config(&format!("{}{PATH}", server.origin), json!({}), &context.budget).with_streaming(true, None) };
        let mut sink = Sink::default();
        let (outcome, _) = generate_streamed(messages(&context.budget), &cfg, limits.transport, &context, &mut sink).await;
        assert!(matches!(outcome.settlement, Settlement::Normal), "responses {responses}: {outcome:?}");
        let terminal = sink.0.last().unwrap();
        assert!(terminal.terminal, "responses {responses}");
        assert_eq!(text_value(&terminal.value), Some("First. Last."), "responses {responses}");
    }
}

#[tokio::test]
async fn an_empty_delta_pending_at_eof_is_a_new_output_update() {
    let delta = |text: &str| response_frame(json!({"type":"response.output_text.delta","delta":text}));
    let server = serve(|_, _| vec![stream_reply(vec![delta("Visible"), delta("")], End::Finish)]).await;
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let mut cfg = responses_config("gpt-5-mini-response-api", true, &context.budget);
    cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
    let mut sink = Sink(Vec::new(), Some(1));
    let (outcome, _) = generate_streamed(messages(&context.budget), &cfg, limits.transport, &context, &mut sink).await;
    assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    let [preview, terminal] = sink.0.as_slice() else { panic!("expected a preview and terminal reply") };
    assert_eq!(text_value(&preview.value), Some("Visible"));
    assert_eq!(text_value(&terminal.value), text_value(&preview.value));
    assert!(terminal.terminal && !terminal.terminal_repeat);
}

#[tokio::test]
async fn stock_responses_uses_official_endpoint_and_preserves_thinking_and_text() {
    for (model, wire_model, effort, completion_suffix) in [
        ("gpt41-mini-response-api", "gpt-4.1-mini", None, None),
        ("gpt-5.5-response-api", "gpt-5.5", Some("xhigh"), None),
        ("gpt-5-mini-response-api", "gpt-5-mini", Some("high"), Some("\r\n\r\n")),
        ("gpt-5-mini-response-api", "gpt-5-mini", Some("high"), Some("")),
    ] {
        let streaming = completion_suffix.is_some();
        let content = format!("Synthetic development {DIRECT_KEY} 끝");
        let completed = json!({"status":"completed","output_text":content,"output":[{"type":"reasoning",
            "summary":[{"type":"summary_text","text":"합성🐿️"}]}]});
        let server = serve(|_, _| if let Some(suffix) = completion_suffix {
            let reason = response_frame(json!({"type":"response.reasoning_summary_text.delta","delta":"합성🐿️"}));
            let delta = if suffix.is_empty() { content.as_str() } else { "Synthetic development" };
            let event = json!({"type":"response.completed","response":completed});
            let split = reason.windows(4).position(|bytes| bytes == "🐿".as_bytes()).unwrap() + 1;
            vec![stream_reply(vec![reason[..split].to_vec(), reason[split..].to_vec(),
                response_frame(json!({"type":"response.output_text.delta","delta":delta})),
                format!("data: {event}{suffix}").into_bytes()], End::Finish)]
        } else { vec![reply("200 OK", completed.to_string().into_bytes())] }).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut cfg = responses_config(model, streaming, budget);
        let built = build(messages(budget), &cfg, budget).unwrap();
        assert_eq!(built.spec.url, "https://api.openai.com/v1/responses");
        assert_eq!(cfg.model_label(), model);
        cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
        let mut sink = Sink::default();
        let outcome = if streaming {
            let (outcome, allow_retry) = generate_streamed(messages(budget), &cfg, limits.transport, &context, &mut sink).await;
            assert!(!allow_retry);
            outcome
        } else { generate(messages(budget), &cfg, limits.transport, &context, &mut sink).await };
        assert!(matches!(outcome.settlement, Settlement::Normal), "{model}: {outcome:?}");
        let terminal = sink.0.last().unwrap();
        assert!(terminal.terminal && terminal.buffered != streaming);
        assert_eq!(text_value(&terminal.value), Some("<Thoughts>\n\n합성🐿️\n\n</Thoughts>\nSynthetic development [redacted] 끝"));
        if let Some(suffix) = completion_suffix {
            let preview = sink.0.iter().rev().find(|snapshot| !snapshot.terminal).unwrap();
            assert_eq!(text_value(&preview.value), text_value(&terminal.value));
            assert_eq!(terminal.terminal_repeat, !suffix.is_empty(), "completion suffix {suffix:?}");
        }

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", RESPONSES_PATH));
        assert_eq!(request.header("authorization"), Some(format!("Bearer {DIRECT_KEY}").as_str()));
        assert_eq!(request.header("x-trace"), None);
        assert_eq!(request.body, built.spec.body);
        let body: Json = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], wire_model);
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], streaming);
        assert_eq!(body["max_output_tokens"], 64);
        assert_eq!(body["temperature"], 0.37);
        assert_eq!(body["top_p"], 0.72);
        assert!(body.get("n").is_none() && body.get("service_tier").is_none() && body.get("frequency_penalty").is_none());
        if let Some(effort) = effort {
            assert_eq!(body["reasoning"], json!({"effort":effort,"summary":"auto"}));
            assert_eq!(body["text"], json!({"verbosity":"low"}));
            assert_eq!(body["input"][0]["role"], "developer");
        } else {
            assert!(body.get("reasoning").is_none() && body.get("text").is_none());
            assert_eq!(body["input"][0]["role"], "system");
        }
        assert_eq!(body["input"][1]["status"], "completed");
        assert_eq!(body["input"][1]["content"][0]["type"], "output_text");
    }
}

#[tokio::test]
async fn responses_retries_a_complete_missing_mime_rejection_only_before_acceptance() {
    for (reply, retry, error_output) in [
        (respond("200 OK", &[], vec![format!("Rejected {DIRECT_KEY}").into_bytes()], End::Finish), true, false),
        (respond("200 OK", &[], Vec::new(), End::Reset), false, false),
        (stream_reply(Vec::new(), End::Reset), false, false),
        (stream_reply(vec![response_frame(json!({"type":"response.failed","error":{"message":format!("Failed {DIRECT_KEY}")}}))], End::Finish), false, true),
    ] {
        let server = serve(|_, _| vec![reply]).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut cfg = responses_config("gpt-5-mini-response-api", true, budget);
        cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
        let mut sink = Sink::default();
        let (outcome, allow_retry) = generate_streamed(messages(budget), &cfg, limits.transport, &context, &mut sink).await;
        assert_eq!(allow_retry, retry, "{outcome:?}");
        if error_output {
            assert!(matches!(outcome.settlement, Settlement::Normal));
            assert_eq!(text_value(&sink.0.last().unwrap().value), Some(r#"{"message":"Failed [redacted]"}"#));
        } else if retry {
            assert_eq!(failure(&outcome), ("decode", Some(200), None, "Rejected [redacted]".into()));
        } else {
            assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Provider { stage: Stage::Body, .. })));
        }
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn buffered_responses_keep_http_and_incomplete_failure_messages_distinct() {
    for (status, body, expected) in [
        ("429 Too Many Requests", json!({"error":{"message":format!("Rejected {DIRECT_KEY}")}}),
            ("http", Some(429), Some("httpError"), r#"{"error":{"message":"Rejected [redacted]"}}"#)),
        ("200 OK", json!({"status":"incomplete","output_text":format!("Partial {DIRECT_KEY}"),"incomplete_details":{"reason":"max_output_tokens"}}),
            ("decode", Some(200), None, "Incomplete response: max_output_tokens\nPartial [redacted]")),
    ] {
        let server = serve(|_, _| vec![reply(status, body.to_string().into_bytes())]).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut cfg = responses_config("gpt41-mini-response-api", false, budget);
        cfg.set_direct_test_url(format!("{}{RESPONSES_PATH}", server.origin));
        let mut sink = Sink::default();
        let outcome = generate(messages(budget), &cfg, limits.transport, &context, &mut sink).await;
        let actual = failure(&outcome);
        assert_eq!((actual.0, actual.1, actual.2, actual.3.as_str()), expected);
        assert!(sink.0.is_empty());
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn direct_stock_chat_uses_fixed_openai_url_and_the_catalog_wire_model() {
    for (model_id, wire_model, role, token_limit, effort, streaming) in [
        ("gpt-5.5", "gpt-5.5", "developer", "max_completion_tokens", Some("xhigh"), false),
        ("gpt-5-mini", "gpt-5-mini", "developer", "max_completion_tokens", Some("high"), true),
        ("gpt41-mini", "gpt-4.1-mini", "system", "max_tokens", None, false),
    ] {
        let content = format!("Synthetic development {DIRECT_KEY} suffix.");
        let server = serve(|_, _| if streaming {
            let delta = json!({"choices":[{"index":0,"delta":{"content":content}}]});
            vec![stream_reply(vec![format!("data: {delta}\n\ndata: [DONE]\n\n").into_bytes()], End::Finish)]
        } else {
            vec![reply("200 OK", json!({"choices":[{"message":{"role":"assistant","content":content}}]}).to_string().into_bytes())]
        }).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut model = config("http://synthetic-proxy.invalid/ignored", json!({
            "aiModel": model_id, "openAIKey": DIRECT_KEY, "openAIFlexProcessing": true, "reasoningEffort": 3, "verbosity": 2,
            "applyAdditionalParamsToAll": true, "additionalParams": [["header::X-Trace-Mode", "development"], ["logit_bias", r#"json::{"1":10}"#]],
        }), budget).with_streaming(streaming, None);
        let built = build(messages(budget), &model, budget).expect("direct Chat with explicit bias");
        let spec = &built.spec;
        assert_eq!(spec.url, "https://api.openai.com/v1/chat/completions");
        assert!(!format!("{model:?} {built:?}").contains(DIRECT_KEY));
        let body: Json = serde_json::from_slice(&spec.body).unwrap();
        assert_eq!((body["model"].as_str(), body["messages"][0]["role"].as_str(), body[token_limit].as_i64()),
            (Some(wire_model), Some(role), Some(128)));
        assert_eq!(body.get("reasoning_effort").and_then(Json::as_str), effort);
        assert_eq!(body.get("verbosity").and_then(Json::as_str), effort.map(|_| "high"));
        assert_eq!(body["service_tier"], "flex");
        assert_eq!(body["logit_bias"], json!({"1":10}));
        assert_eq!(body["stream"], streaming);
        assert_eq!(model.model_label(), model_id);
        model.set_direct_test_url(format!("{}{PATH}", server.origin));
        let mut sink = Sink::default();
        let outcome = if streaming {
            let (outcome, allow_retry) = generate_streamed(messages(budget), &model, limits.transport, &context, &mut sink).await;
            assert!(!allow_retry);
            outcome
        } else { generate(messages(budget), &model, limits.transport, &context, &mut sink).await };
        assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
        let terminal = sink.0.last().unwrap();
        assert!(terminal.terminal && terminal.buffered != streaming);
        assert_eq!(text_value(&terminal.value), Some("Synthetic development [redacted] suffix."));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, PATH);
        let authorization = format!("Bearer {DIRECT_KEY}");
        assert_eq!(requests[0].header("authorization"), Some(authorization.as_str()));
        assert_eq!(requests[0].header("x-trace-mode"), Some("development"));
        assert_eq!(requests[0].body, spec.body);
    }
}

#[test]
fn additional_parameter_tools_are_sent_and_declined_only_for_a_direct_auxiliary_request() {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let budget = &context.budget;
    for model in ["gpt41-mini", "deepinfra_deepseek-ai/DeepSeek-V3", "reverse_proxy"] {
        let cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":model,
            "applyAdditionalParamsToAll":true,"additionalParams":[["response_format.type","json_object"]]}), budget);
        let request = build(messages(budget), &cfg, budget).unwrap();
        let body: Json = serde_json::from_slice(&request.spec.body).unwrap();
        assert_eq!(body["response_format"], json!({"type":"json_object"}), "{model}");
    }
    for (parameter, declared) in [
        ("tools", json!([{"type":"function","function":{"name":"synthetic"}}])),
        ("functions", json!([{"name":"synthetic"}])),
    ] {
        for model in ["gpt41-mini", "deepinfra_deepseek-ai/DeepSeek-V3", "reverse_proxy"] {
            let mut cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":model,
                "applyAdditionalParamsToAll":true,"additionalParams":[[parameter, format!("json::{declared}")]]}), budget);
            let request = build(messages(budget), &cfg, budget).unwrap();
            let body: Json = serde_json::from_slice(&request.spec.body).unwrap();
            assert_eq!(body[parameter], declared, "{model}");
            let auxiliary = validate(messages(budget), &mut cfg, budget);
            assert!(auxiliary.is_ok(), "{model} {parameter}: {auxiliary:?}");
        }
    }
    for model in ["gpt41-mini", "deepinfra_deepseek-ai/DeepSeek-V3", "reverse_proxy"] {
        let mut cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":model,
            "applyAdditionalParamsToAll":true,"additionalParams":[["logit_bias",r#"json::{"1":10}"#]]}), budget);
        cfg.offer(vec![ToolSpec {
            name: Value::Text(Text::from_str("synthetic_lookup", budget).unwrap()),
            description: Value::Text(Text::from_str("Synthetic lookup.", budget).unwrap()),
            input_schema: json::parse_json(r#"{"type":"object","properties":{}}"#, budget).unwrap(),
        }]);
        let request = build(messages(budget), &cfg, budget).expect("tool-enabled Chat with explicit bias");
        let body: Json = serde_json::from_slice(&request.spec.body).unwrap();
        assert_eq!(body["tools"][0]["function"]["name"], "synthetic_lookup");
        assert_eq!(body["logit_bias"], json!({"1":10}), "{model}");
    }
    let cfg = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":"gpt41-mini",
        "applyAdditionalParamsToAll":true,"additionalParams":[["n","2"],["tools","json::[]"],["response_format.type","text"]]}), budget);
    assert!(build(messages(budget), &cfg, budget).is_ok());
}

// `genTime` above 1 on a direct `gpt` chat model asks for that many choices. A buffered reply hands over every choice's
// text as a `multiline` result, and a streamed one keeps choice 0 as TS stores it. A Continue asks for one choice.
#[tokio::test]
async fn direct_chat_multiple_choices_send_n_and_keep_every_buffered_choice() {
    for (streaming, continuing) in [(false, false), (true, false), (false, true)] {
        let server = serve(move |_, _| if streaming {
            let frames = [
                json!({"choices":[{"index":1,"delta":{"content":"Second "}}]}),
                json!({"choices":[{"index":0,"delta":{"content":format!("First {DIRECT_KEY}")}}]}),
                json!({"choices":[{"index":0,"delta":{"content":" choice."},"finish_reason":format!("stop {DIRECT_KEY}")}]}),
                json!({"choices":[{"index":1,"delta":{"content":"choice."},"finish_reason":"length"}]}),
            ];
            let body = frames.iter().map(|frame| format!("data: {frame}\n\n")).collect::<String>() + "data: [DONE]\n\n";
            vec![stream_reply(vec![body.into_bytes()], End::Finish)]
        } else {
            vec![reply("200 OK", json!({"choices":[
                {"index":0,"message":{"role":"assistant","content":format!("First {DIRECT_KEY} choice.")},"finish_reason":format!("stop {DIRECT_KEY}")},
                {"index":1,"message":{"role":"assistant","content":"Second choice."},"finish_reason":"length"}]}).to_string().into_bytes())]
        }).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let mut model = config("http://synthetic-proxy.invalid/ignored", json!({"aiModel":"gpt-5.5","openAIKey":DIRECT_KEY,"genTime":2}), budget)
            .with_streaming(streaming, None).with_continue(continuing);
        model.set_direct_test_url(format!("{}{PATH}", server.origin));
        let mut sink = Sink::default();
        let outcome = if streaming {
            generate_streamed(messages(budget), &model, limits.transport, &context, &mut sink).await.0
        } else { generate(messages(budget), &model, limits.transport, &context, &mut sink).await };
        assert!(matches!(outcome.settlement, Settlement::Normal), "{streaming} {continuing}: {outcome:?}");
        let requests = server.requests();
        let body: Json = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body.get("n").cloned(), (!continuing).then(|| json!(2)), "{streaming} {continuing}");
        let terminal = sink.0.last().unwrap();
        assert_eq!(terminal.multiline_role, (!streaming && !continuing).then_some(MessageRole::Char));
        let reasons: &[&str] = if streaming || continuing { &["stop [redacted]"] } else { &["stop [redacted]", "length"] };
        assert_eq!(terminal.finish.iter().map(Option::as_deref).collect::<Vec<_>>(), reasons.iter().map(|reason| Some(*reason)).collect::<Vec<_>>());
        assert!(sink.0.iter().all(|snapshot| snapshot.terminal || snapshot.finish.is_empty()), "{streaming} {continuing}");
        if terminal.multiline_role.is_some() {
            let lines: Vec<_> = terminal.value.array().unwrap().iter().map(text_value).collect();
            assert_eq!(lines, [Some("First [redacted] choice."), Some("Second choice.")]);
        } else {
            assert_eq!(text_value(&terminal.value), Some("First [redacted] choice."), "{streaming} {continuing}");
        }
    }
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
async fn a_data_url_answers_with_its_body_and_a_url_fetch_refuses_fails_without_a_request() {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    // `{"choices":[{"message":{"role":"assistant","content":"From data."}}]}`
    let data = "data:application/json;base64,eyJjaG9pY2VzIjpbeyJtZXNzYWdlIjp7InJvbGUiOiJhc3Npc3RhbnQiLCJjb250ZW50IjoiRnJvbSBkYXRhLiJ9fV19";
    let mut sink = Sink::default();
    let outcome = generate(messages(&context.budget), &config(data, json!({}), &context.budget), limits.transport, &context, &mut sink).await;
    assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    assert_eq!(sink.0.len(), 1);
    assert_eq!(text_value(&sink.0[0].value), Some("From data."));

    let server = serve(|_, _| vec![reply("200 OK", completion())]).await;
    let port = server.origin.rsplit(':').next().unwrap().to_owned();
    for url in [format!("http://user@127.0.0.1:{port}{PATH}"), format!("ftp://127.0.0.1:{port}{PATH}"), PATH.to_owned()] {
        let mut sink = Sink::default();
        let outcome = generate(messages(&context.budget), &config(&url, json!({}), &context.budget), limits.transport, &context, &mut sink).await;
        let (category, status, prefix, _) = failure(&outcome);
        assert_eq!((category, status, prefix), ("network", None, Some("httpError")), "{url}");
        assert!(sink.0.is_empty(), "{url}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_streamed_data_url_answers_with_its_body_as_the_event_stream() {
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    // Two `choices[0].delta.content` events, `From ` and `data.`, then `[DONE]`.
    let data = "data:text/event-stream;base64,ZGF0YTogeyJjaG9pY2VzIjpbeyJpbmRleCI6MCwiZGVsdGEiOnsiY29udGVudCI6IkZyb20gIn19XX0KCmRhdGE6IHsiY2hvaWNlcyI6W3siaW5kZXgiOjAsImRlbHRhIjp7ImNvbnRlbnQiOiJkYXRhLiJ9fV19CgpkYXRhOiBbRE9ORV0KCg==";
    let config = config(data, json!({}), &context.budget).with_streaming(true, None);
    let mut sink = Sink::default();
    let (outcome, allow_retry) = generate_streamed(messages(&context.budget), &config, limits.transport, &context, &mut sink).await;
    assert!(!allow_retry && matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
    let terminal = sink.0.last().unwrap();
    assert!(terminal.terminal && !terminal.buffered);
    assert_eq!(text_value(&terminal.value), Some("From data."));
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
