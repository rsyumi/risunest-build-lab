//! Model records, memory models and tokenizers of a send.
use super::*;
use super::super::cbs::HostCapture;

const REQUESTS: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/requests.cases.json");
const REQUESTS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/requests.expected.json");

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
