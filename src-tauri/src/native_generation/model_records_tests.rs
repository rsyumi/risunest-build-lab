//! Model records, memory models and tokenizers of a send.
use super::*;
use super::super::cbs::HostCapture;

const REQUESTS: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/requests.cases.json");
const REQUESTS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/requests.expected.json");
const CUSTOMS: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/customs.cases.json");
const CUSTOMS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/customs.expected.json");

// The page's reports for the selected models, as `captureSelectedModels` recorded them.
fn reporting(models: &str) -> HostCapture {
    let mut host = serde_json::to_value(output_host(false)).unwrap();
    host["models"] = serde_json::from_str(models).unwrap();
    serde_json::from_value(host).unwrap()
}

fn buffered_reply(path: &str) -> Reply {
    let body = match path {
        path if path.ends_with("/v1/messages") => json!({"content":[{"type":"text","text":"Reply."}]}),
        path if path.ends_with("/v1/responses") => json!({"output":[{"type":"message","content":[{"type":"output_text","text":"Reply."}]}]}),
        path if path.contains(":generateContent") => json!({"candidates":[{"content":{"parts":[{"text":"Reply."}]}}]}),
        _ => json!({"choices":[{"message":{"content":"Reply."}}]}),
    };
    Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() }
}

#[tokio::test]
async fn a_send_reaches_the_provider_of_a_model_only_the_page_can_place() {
    let (definitions, expected) = buffered_oracle(REQUESTS, REQUESTS_EXPECTED);
    let prompt = ["messages", "contents", "input", "system", "systemInstruction"];
    let mut sent = 0;
    for (case, row) in definitions["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        // The stored address of the custom model is no loopback one, and the core replay covers the stream flag.
        if id == "stored-custom" || case["stream"] == true { continue; }
        let result = &row["result"];
        let preview: Value = serde_json::from_str(result["preview"].as_str().unwrap()).unwrap();
        let url = url::Url::parse(preview["url"].as_str().unwrap()).unwrap();
        let server = serve(vec![Reply::Route(Arc::new(|request: &loopback::Request| Some(buffered_reply(&request.path))))]).await;
        let mut settings = definitions["baseDb"].clone();
        settings.as_object_mut().unwrap().extend(case["db"].as_object().cloned().unwrap_or_default());
        let mut preset = settings.clone();
        preset["aiModel"] = case.get("mainModel").unwrap_or(&case["model"]).clone();
        if case["mainModel"] != Value::Null {
            preset["seperateModelsForAxModels"] = json!(true);
            preset["seperateModels"] = json!({"model": case["model"]});
        }
        let mut harness = output_harness(&server.origin, &json!({"root": settings, "preset": preset}));
        harness.intent.host = Some(reporting(result["host"].as_str().unwrap()));
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: {other:?}"),
        };
        let path = url.path();
        if path.ends_with("/v1/messages") { ready.set_anthropic_test_url(format!("{}{path}", server.origin)); }
        else if path.starts_with("/v1beta/") { ready.set_gemini_test_origin(&server.origin); }
        else { ready.set_openai_direct_test_url(format!("{}{path}", server.origin)); }
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        assert_eq!(requests[0].path, url.query().map_or(path.to_owned(), |query| format!("{path}?{query}")), "{id}");
        for (name, value) in preview["headers"].as_object().unwrap() {
            if ["authorization", "x-api-key"].contains(&name.to_ascii_lowercase().as_str()) {
                assert_eq!(requests[0].header(&name.to_ascii_lowercase()).map(str::trim), value.as_str().map(str::trim), "{id}: {name}");
            }
        }
        let fields = |body: &Value| body.as_object().unwrap().iter().filter(|(name, _)| !prompt.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone())).collect::<serde_json::Map<_, _>>();
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(fields(&body), fields(&preview["body"]), "{id}");
        let reply = harness.messages().pop().unwrap();
        assert_eq!(reply["data"], "Reply.", "{id}");
        if case["mainModel"] == Value::Null { assert_eq!(reply["generationInfo"]["model"], result["label"], "{id}"); }
        sent += 1;
    }
    assert_eq!(sent, 21);
}

// The answer of every custom format in one body; each reader takes its own part.
fn custom_reply() -> Reply {
    Reply::Respond { status: "200 OK", body: json!({
        "choices": [{"text":"Reply."}], "results": [{"text":"Reply."}], "data": ["Reply."], "output": "Reply.",
        "content": [{"type":"text","text":"Reply."}], "candidates": [{"content":{"parts":[{"text":"Reply."}]}}],
    }).to_string().into_bytes() }
}

#[tokio::test]
async fn a_send_reaches_the_server_of_a_custom_model_in_every_offered_format() {
    let (definitions, expected) = buffered_oracle(CUSTOMS, CUSTOMS_EXPECTED);
    let prompt = ["messages", "contents", "system", "systemInstruction", "prompt", "input", "text"];
    let mut sent = Vec::new();
    for (case, row) in definitions["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        let result = &row["result"];
        let preview: Value = serde_json::from_str(result["preview"].as_str().unwrap()).unwrap();
        let (url, headers, body) = if let Some(call) = result.get("sent") {
            let headers = call["headers"].as_array().unwrap().iter()
                .map(|header| (header[0].as_str().unwrap().to_ascii_lowercase(), header[1].as_str().unwrap().to_owned())).collect();
            (call["url"].as_str(), headers, serde_json::from_str(call["body"].as_str().unwrap()).unwrap())
        } else {
            let headers = preview["headers"].as_object().into_iter().flatten()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str().unwrap().to_owned())).collect();
            (preview["url"].as_str(), headers, preview["body"].clone())
        };
        let headers: std::collections::BTreeMap<String, String> = headers;
        // The two providers without a test origin keep their fixed address, and a stream has its own replies.
        let Some(url) = url.map(|url| url::Url::parse(url).unwrap()) else { continue };
        let host = url.host_str().unwrap();
        if ["api.openai.com", "api.tringpt.com"].contains(&host) || url.scheme() == "wss" || body["stream"] == true
            || url.path().ends_with(":streamGenerateContent") { continue; }

        let server = serve(vec![Reply::Route(Arc::new(|_: &loopback::Request| Some(custom_reply())))]).await;
        let local = |value: &Value| -> Value {
            let text = ["https://custom.example.test", "http://kobold.example.test:5001", "https://ooba.example.test"].iter()
                .fold(value.to_string(), |text, origin| text.replace(origin, &server.origin));
            serde_json::from_str(&text).unwrap()
        };
        let mut settings = local(&definitions["baseDb"]);
        settings["useStreaming"] = json!(case["stream"] == true);
        settings["customModels"] = local(&case["customModels"]);
        settings.as_object_mut().unwrap().extend(case["db"].as_object().cloned().unwrap_or_default());
        let mut preset = settings.clone();
        preset["aiModel"] = case["model"].clone();
        let mut harness = output_harness(&server.origin, &json!({"root": settings, "preset": preset}));
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: {other:?}"),
        };
        // 2026-01-02T03:04:05Z, the clock of the recording.
        if host.ends_with(".amazonaws.com") { ready.set_bedrock_test_origin(&server.origin, 1_767_323_045_000); }
        else if host.ends_with(".googleapis.com") { ready.set_gemini_test_origin(&server.origin); }
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        assert_eq!(requests[0].path, url.query().map_or(url.path().to_owned(), |query| format!("{}?{query}", url.path())), "{id}");
        // The signature covers the body, whose prompt is the fixture's own.
        let shown = |value: &str| value.split(", Signature=").next().unwrap().trim().to_owned();
        for name in ["authorization", "x-api-key", "x-synthetic", "x-amz-date"] {
            assert_eq!(requests[0].header(name).map(shown), headers.get(name).map(|value| shown(value)), "{id}: {name}");
        }
        let fields = |body: &Value| body.as_object().unwrap().iter().filter(|(name, _)| !prompt.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone())).collect::<serde_json::Map<_, _>>();
        assert_eq!(fields(&serde_json::from_slice(&requests[0].body).unwrap()), fields(&body), "{id}");
        let reply = harness.messages().pop().unwrap();
        assert_eq!((&reply["data"], &reply["generationInfo"]["model"]), (&json!("Reply."), &result["label"]), "{id}");
        sent.push(id.to_owned());
    }
    assert_eq!(sent.len(), 39, "{sent:?}");
}

#[tokio::test]
async fn a_model_no_provider_takes_fails_after_its_retries_unless_a_fallback_answers() {
    let server = serve(vec![custom_reply()]).await;
    let models = json!([
        {"id":"xcustom:::unknown","internalId":"unknown","format":10,"url":server.origin,"key":"synthetic-key","flags":[]},
        {"id":"xcustom:::known","internalId":"known","format":1,"url":format!("{}/generate", server.origin),"key":"synthetic-key","flags":[]},
    ]);
    for (settings, fallback) in [
        (json!({"aiModel":"xcustom:::unknown"}), false),
        (json!({"aiModel":"reverse_proxy","customAPIFormat":3,"forceReplaceUrl":server.origin}), false),
        (json!({"aiModel":"xcustom:::unknown","fallbackModels":{"model":["xcustom:::known"]}}), true),
    ] {
        let mut harness = output_harness(&server.origin, &json!({"preset":settings,
            "root":{"customModels":models,"requestRetrys":1,"useStreaming":false}}));
        let before = harness.messages();
        let ready = harness.ready().await;
        let execution = finish(harness.execute(ready)).await;
        if fallback {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.messages().last().unwrap()["generationInfo"]["model"], "xcustom:::known");
        } else {
            assert_eq!(phase(&execution), Phase::Failed, "{settings}");
            let failure = &execution.diagnostic.as_ref().unwrap().failure;
            assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.http_status), ("decode", Some("unknown-model"), None));
            assert_eq!(harness.messages(), before);
        }
        assert_eq!(server.requests().len(), usize::from(fallback));
    }
}
