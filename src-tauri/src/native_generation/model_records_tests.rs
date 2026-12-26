//! Model records, memory models and tokenizers of a send.
use super::*;
use super::super::{
    aux_request::{self, AuxContext, Overrides},
    cbs::{HostCapture, PluginCapture},
    host_port::HostPort,
    inputs::{effective_settings, PreparationError as Refusal},
    ollama_decode::Cancellation,
    operation::FollowUp,
    owner::CompatibleProvider,
    page_model::tests::{word_ids, ModelPage},
    prepare::PREPARATION_LIMITS,
    profile::{self, Profile},
};
use risunest_ir::{stage::{HostReply, SubRequest}, Text};
use risunest_records::preset::MIRRORS;
use std::{collections::BTreeMap, sync::atomic::{AtomicBool, Ordering}};

const REQUESTS: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/requests.cases.json");
const REQUESTS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/requests.expected.json");
const CUSTOMS: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/customs.cases.json");
const CUSTOMS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/customs.expected.json");
const PAGE_MODELS: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/web-llm/requests.cases.json");
const PAGE_MODELS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/web-llm/requests.expected.json");
const RECORDS_EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/providers/models/records.expected.json");
// 2026-01-02T03:04:05Z, the clock of the recording.
const RECORDED_AT: i64 = 1_767_323_045_000;

// The page's reports for the selected models, as `captureSelectedModels` recorded them, once its plugins have started.
fn reporting(models: &str) -> HostCapture {
    let mut host = serde_json::to_value(output_host(false)).unwrap();
    host["models"] = serde_json::from_str(models).unwrap();
    host["plugins"] = serde_json::to_value(PluginCapture { settled: true, ..Default::default() }).unwrap();
    serde_json::from_value(host).unwrap()
}

/// The request TypeScript sent, or the one its preview shows for a provider the recording did not call.
struct Recorded { url: url::Url, headers: BTreeMap<String, String>, body: Value }

impl Recorded {
    fn of(result: &Value) -> Option<Self> {
        let preview: Value = serde_json::from_str(result["preview"].as_str().unwrap()).unwrap();
        let (url, headers, body): (_, BTreeMap<_, _>, _) = if let Some(call) = result.get("sent") {
            let headers = call["headers"].as_array().unwrap().iter()
                .map(|header| (header[0].as_str().unwrap().to_ascii_lowercase(), header[1].as_str().unwrap().to_owned())).collect();
            (call["url"].as_str(), headers, serde_json::from_str(call["body"].as_str().unwrap()).unwrap())
        } else {
            let headers = preview["headers"].as_object().into_iter().flatten()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str().unwrap().to_owned())).collect();
            (preview["url"].as_str(), headers, preview["body"].clone())
        };
        Some(Self { url: url::Url::parse(url?).unwrap(), headers, body })
    }

    // A stream has its own replies.
    fn streams(&self) -> bool {
        self.url.scheme() == "wss" || self.body["stream"] == true || self.url.path().ends_with(":streamGenerateContent")
    }

    // Compares everything but the prompt, which is the fixture's own.
    fn assert_sent(&self, request: &loopback::Request, id: &str) {
        let path = self.url.path();
        assert_eq!(request.path, self.url.query().map_or(path.to_owned(), |query| format!("{path}?{query}")), "{id}");
        // The signature covers the body.
        let shown = |value: &str| value.split(", Signature=").next().unwrap().trim().to_owned();
        for name in ["authorization", "x-api-key", "x-synthetic", "x-amz-date"] {
            assert_eq!(request.header(name).map(shown), self.headers.get(name).map(|value| shown(value)), "{id}: {name}");
        }
        let prompt = ["messages", "contents", "system", "systemInstruction", "prompt", "input", "text"];
        let fields = |body: &Value| body.as_object().unwrap().iter().filter(|(name, _)| !prompt.contains(&name.as_str()))
            .map(|(name, value)| (name.clone(), value.clone())).collect::<serde_json::Map<_, _>>();
        assert_eq!(fields(&serde_json::from_slice(&request.body).unwrap()), fields(&self.body), "{id}");
    }
}

/// The settings of a recorded case with the servers it names on the loopback one.
fn recorded_settings(definitions: &Value, case: &Value, origin: &str) -> Value {
    let mut settings = definitions["baseDb"].clone();
    settings.as_object_mut().unwrap().extend(case["db"].as_object().cloned().unwrap_or_default());
    if case["customModels"].is_array() { settings["customModels"] = case["customModels"].clone(); }
    settings["useStreaming"] = json!(case["stream"] == true);
    // The selected persona names the user.
    if let Some(name) = settings.get("username").cloned() {
        settings["personas"] = json!([{"id":"persona-a","name":name,"personaPrompt":"","note":"","icon":""}]);
    }
    let text = ["https://custom.example.test", "http://kobold.example.test:5001", "https://ooba.example.test"].iter()
        .fold(settings.to_string(), |text, address| text.replace(address, origin));
    serde_json::from_str(&text).unwrap()
}

/// The preset that holds `settings`, whose mirrored fields have a preset name.
fn preset_of(settings: &Value) -> Value {
    let mut preset = settings.clone();
    for (name, field) in MIRRORS.iter().filter(|(name, field)| name != field) {
        if let Some(value) = settings.get(*name) { preset[*field] = value.clone(); }
    }
    preset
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
    let mut sent = 0;
    for (case, row) in definitions["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        // The custom model has its own cases, and the core replay covers the stream flag.
        if id.starts_with("stored-custom") || case["stream"] == true { continue; }
        let result = &row["result"];
        let recorded = Recorded::of(result).unwrap();
        let server = serve(vec![Reply::Route(Arc::new(|request: &loopback::Request| Some(buffered_reply(&request.path))))]).await;
        let settings = recorded_settings(&definitions, case, &server.origin);
        let mut preset = preset_of(&settings);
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
        let path = recorded.url.path();
        if path.ends_with("/v1/messages") { ready.set_anthropic_test_url(format!("{}{path}", server.origin)); }
        else if path.starts_with("/v1beta/") { ready.set_gemini_test_origin(&server.origin); }
        else { ready.set_openai_direct_test_url(format!("{}{path}", server.origin)); }
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        recorded.assert_sent(&requests[0], id);
        let reply = harness.messages().pop().unwrap();
        assert_eq!(reply["data"], "Reply.", "{id}");
        if case["mainModel"] == Value::Null { assert_eq!(reply["generationInfo"]["model"], result["label"], "{id}"); }
        sent += 1;
    }
    assert_eq!(sent, 28);
}

/// The text of [`custom_reply`]. NovelList quotes the speech of each speaker.
fn custom_text(id: &str) -> &'static str { if id.starts_with("novellist") { "「Reply.」" } else { "Reply." } }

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
    let mut sent = Vec::new();
    for (case, row) in definitions["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        let Some(recorded) = Recorded::of(&row["result"]).filter(|recorded| !recorded.streams()) else { continue };
        let server = serve(vec![Reply::Route(Arc::new(|_: &loopback::Request| Some(custom_reply())))]).await;
        let settings = recorded_settings(&definitions, case, &server.origin);
        let mut preset = preset_of(&settings);
        preset["aiModel"] = case["model"].clone();
        let mut harness = output_harness(&server.origin, &json!({"root": settings, "preset": preset}));
        let _app = id.contains("image").then(|| super::vertex_send::bind_image_writer(&mut harness));
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: {other:?}"),
        };
        match recorded.url.host_str().unwrap() {
            host if host.ends_with(".example.test") => {}
            host if host.ends_with(".amazonaws.com") => ready.set_bedrock_test_origin(&server.origin, RECORDED_AT),
            host if host.ends_with(".googleapis.com") => ready.set_gemini_test_origin(&server.origin),
            "api.openai.com" => ready.set_legacy_instruct_test_origin(&server.origin),
            "api.tringpt.com" => ready.set_novellist_test_origin(&server.origin),
            "api.novelai.net" => ready.set_novelai_test_origin(&server.origin),
            other => panic!("{id}: {other}"),
        }
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        recorded.assert_sent(&requests[0], id);
        let reply = harness.messages().pop().unwrap();
        assert_eq!((&reply["data"], &reply["generationInfo"]["model"]), (&json!(custom_text(id)), &row["result"]["label"]), "{id}");
        sent.push(id.to_owned());
    }
    assert_eq!(sent.len(), 42, "{sent:?}");
}

/// Sends the one attempt of an auxiliary plan to the loopback server.
fn point(provider: &mut CompatibleProvider, recorded: &Recorded, origin: &str) {
    let path = recorded.url.path();
    match provider {
        CompatibleProvider::OpenAiCompatible(config) => config.set_direct_test_url(format!("{origin}{path}")),
        CompatibleProvider::Anthropic(config) if recorded.url.host_str().unwrap().ends_with(".amazonaws.com") =>
            config.set_bedrock_test_origin(origin, RECORDED_AT),
        CompatibleProvider::Anthropic(config) => config.set_direct_test_url(format!("{origin}{path}")),
        CompatibleProvider::Gemini(config) => config.set_test_origin(origin),
        CompatibleProvider::NovelAi(config) => config.set_test_origin(origin),
        CompatibleProvider::NovelList(config) => config.set_test_origin(origin),
        CompatibleProvider::LegacyInstruct(config) => config.set_test_origin(origin),
        _ => panic!("{}", recorded.url),
    }
}

#[tokio::test]
async fn an_auxiliary_request_uses_the_server_and_the_credential_of_its_own_model() {
    let mut sent = 0;
    for (definitions, expected) in [buffered_oracle(REQUESTS, REQUESTS_EXPECTED), buffered_oracle(CUSTOMS, CUSTOMS_EXPECTED)] {
        for (case, row) in definitions["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
            let id = case["id"].as_str().unwrap();
            // A separate main model, several choices and the parameters of one model belong to a send.
            if ["stored-custom", "live-openai-separate-parameters"].contains(&id) || case["mainModel"] != Value::Null
                || case["db"]["genTime"] != Value::Null { continue; }
            let Some(recorded) = Recorded::of(&row["result"]).filter(|recorded| !recorded.streams()) else { continue };
            let provider_path = !recorded.url.host_str().unwrap().ends_with(".example.test");
            let custom = case["customModels"].is_array();
            let server = serve(vec![Reply::Route(Arc::new(move |request: &loopback::Request|
                Some(if custom { custom_reply() } else { buffered_reply(&request.path) })))]).await;
            let settings = recorded_settings(&definitions, case, &server.origin);
            let mut preset = preset_of(&settings);
            preset["aiModel"] = json!("ollama-hosted");
            preset["subModel"] = case["model"].clone();
            let mut harness = output_harness(&server.origin, &json!({"root": settings, "preset": preset}));
            harness.intent.host = Some(reporting(row["result"]["host"].as_str().unwrap_or("[]")));
            let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
            let db = effective_settings(&snapshot).unwrap();
            let mut plan = aux_request::resolve("submodel", Overrides::default(), &snapshot, &db, snapshot.host.as_ref(), USER_AGENT)
                .unwrap_or_else(|error| panic!("{id}: {error:?}"));
            // The page would store an image of the reply.
            let images = ["google-image-output", "listed-google-image-flag"].contains(&id);
            assert_eq!(plan.needs_plugin_port(), images, "{id}");
            if provider_path { point(plan.provider_mut().unwrap(), &recorded, &server.origin); }
            let limits = OwnerLimits::production();
            let budget = Budget::new(limits.compat, Arc::new(AtomicBool::new(false))).unwrap();
            let text = |value: &str| Text::from_str(value, &budget).unwrap();
            let request = SubRequest { mode: text("submodel"), options: risunest_ir::Value::Undefined, collect_plugin_stream: false,
                messages: vec![risunest_ir::chat::PromptMessage::new(risunest_ir::chat::Role::User, text("Walk in."))] };
            let user_name = text("Mina");
            let context = AuxContext { limits: limits.transport, budget: &budget, user_name: &user_name, character_name: None,
                plugin_port: images.then(|| Arc::new(HostPort::default())), hypa_v3: false };
            let reply = aux_request::run(&mut plan, &request, context, &Cancellation::new()).await.unwrap_or_else(|error| panic!("{id}: {error:?}"));
            let HostReply::Llm(Ok(output)) = reply else { panic!("{id}: {reply:?}") };
            assert_eq!(output.texts.iter().map(Text::as_unicode).collect::<Vec<_>>(), [Some(custom_text(id))], "{id}");
            let requests = server.requests();
            assert_eq!(requests.len(), 1, "{id}");
            recorded.assert_sent(&requests[0], id);
            sent += 1;
        }
    }
    assert_eq!(sent, 66);
}

#[tokio::test]
async fn a_page_request_goes_to_the_model_the_page_selected_after_its_last_save() {
    let server = serve(vec![custom_reply(), custom_reply()]).await;
    let models = json!([
        {"id":"xcustom:::stored","internalId":"stored","format":1,"url":"http://127.0.0.1:9/stored","key":"synthetic-stored","flags":[]},
        {"id":"xcustom:::selected","internalId":"selected","format":1,"url":format!("{}/selected", server.origin),"key":"synthetic-selected","flags":[]},
        {"id":"xcustom:::lines","internalId":"lines","format":7,"url":format!("{}/lines", server.origin),"key":"synthetic-lines","flags":[]},
    ]);
    let mut harness = output_harness(&server.origin, &json!({
        "preset":{"aiModel":"xcustom:::stored","subModel":"xcustom:::lines"}, "root":{"customModels":models,"requestRetrys":0}}));
    // A NovelList reply keeps its speakers in every mode.
    for (mode, options, path, key, reply) in [
        ("model", json!({"direct":true,"expectedModel":"xcustom:::selected"}), "/selected", "Bearer synthetic-selected",
            json!({"type":"success","result":"Reply."})),
        ("submodel", json!({}), "/lines", "Bearer synthetic-lines",
            json!({"type":"multiline","result":[["char","「Reply.」"]]})),
    ] {
        let request: aux_request::Request = serde_json::from_value(json!({"requestId":path,"mode":mode,"options":options,
            "expectedRevision":harness.store.revision().unwrap(),"messages":[{"role":"user","content":"Walk in."}],
            "characterId":"character","conversationId":"conversation","host":output_host(false)})).unwrap();
        let prepared = request.capture(&mut harness.store, USER_AGENT).unwrap()
            .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
        assert_eq!(serde_json::to_value(prepared.execute(&Cancellation::new(), None).await).unwrap(), reply, "{mode}");
        let sent = server.requests().pop().unwrap();
        assert_eq!((sent.path.as_str(), sent.header("authorization")), (path, Some(key)), "{mode}");
    }
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn every_model_of_the_starting_list_has_a_provider() {
    let recorded: Value = serde_json::from_slice(RECORDS_EXPECTED).unwrap();
    let starting = recorded["cases"].as_array().unwrap().iter().find(|case| case["id"] == "starting-list").unwrap();
    let unserved: Vec<String> = starting["result"]["models"].as_array().unwrap().iter().filter_map(|model| {
        let model: Value = serde_json::from_str(model.as_str().unwrap()).unwrap();
        let id = model["record"]["id"].as_str().unwrap();
        (Profile::select_model(id, &Value::Null, &Value::Null, None) == Profile::Echo).then(|| id.to_owned())
    }).collect();
    assert_eq!(unserved, ["echo_model"]);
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
            assert_eq!((failure.category.as_str(), failure.detail.as_deref(), failure.http_status), ("decode", Some("unknown-model"), None));
            assert_eq!(harness.messages(), before);
        }
        assert_eq!(server.requests().len(), usize::from(fallback));
    }
}

#[test]
fn malformed_model_ids_and_count_keys_read_as_text() {
    let ids = |preset: Value| {
        let mut harness = output_harness("http://127.0.0.1:9", &json!({"root":{"aiModel":"reverse_proxy"},"preset":preset}));
        let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
        profile::send_targets(&snapshot).unwrap().iter().map(|target| target.id.to_owned()).collect::<Vec<_>>()
    };
    assert_eq!(ids(json!({"aiModel":null})), ["gemini-3-flash-preview"]);
    assert_eq!(ids(json!({"aiModel":["gpt4o"]})), [""]);
    assert_eq!(ids(json!({"aiModel":"gpt4o","fallbackModels":{"model":[7,"echo_model"]}})), ["gpt4o", "echo_model"]);

    let budget = Budget::new(PREPARATION_LIMITS, Default::default()).unwrap();
    for (key, printed) in [(json!(7), "7"), (json!(null), ""), (json!({"key":"synthetic"}), "")] {
        let mut harness = output_harness("http://127.0.0.1:9", &json!({"root":{"googleClaudeTokenizing":true,"google":{"accessToken":key}},
            "preset":{"aiModel":"gemini-flash-latest"}}));
        let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
        let count = profile::google_count(&snapshot, &snapshot.root, &budget).unwrap().unwrap();
        assert_eq!(count.access_token.unwrap().as_unicode(), Some(printed));
    }
}

#[tokio::test]
async fn a_model_of_the_page_runs_with_the_recorded_request() {
    let (definitions, expected) = buffered_oracle(PAGE_MODELS, PAGE_MODELS_EXPECTED);
    for (case, row) in definitions["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        let run = &row["result"]["runs"][0];
        let reply = case.get("reply").unwrap_or(&json!("The hall is dark.")).as_str().unwrap_or_default().to_owned();
        let page = ModelPage::serve(run["model"].as_str().unwrap(), move |_| Some(json!({"value":reply})));
        let settings = recorded_settings(&definitions, case, "http://127.0.0.1:9");
        let mut preset = preset_of(&settings);
        preset["aiModel"] = json!("ollama-hosted");
        preset["subModel"] = case["model"].clone();
        let mut harness = output_harness("http://127.0.0.1:9", &json!({"root": settings, "preset": preset}));
        let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
        let db = effective_settings(&snapshot).unwrap();
        let overrides = Overrides { max_tokens: case["maxTokens"].as_f64(), temperature: case["temperature"].as_f64(), ..Default::default() };
        let mut plan = aux_request::resolve("submodel", overrides, &snapshot, &db, snapshot.host.as_ref(), USER_AGENT)
            .unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let limits = OwnerLimits::production();
        let budget = Budget::new(limits.compat, Arc::new(AtomicBool::new(false))).unwrap();
        let text = |value: &str| Text::from_str(value, &budget).unwrap();
        let messages = definitions["messages"].as_array().unwrap().iter().map(|message| {
            use risunest_ir::chat::{PromptMessage, Role};
            let role = match message["role"].as_str().unwrap() { "system" => Role::System, "user" => Role::User, _ => Role::Assistant };
            PromptMessage::new(role, text(message["content"].as_str().unwrap()))
        }).collect();
        let request = SubRequest { mode: text("submodel"), options: risunest_ir::Value::Undefined, collect_plugin_stream: false, messages };
        let user_name = text("Mina");
        let context = AuxContext { limits: limits.transport, budget: &budget, user_name: &user_name, character_name: None,
            plugin_port: None, hypa_v3: false };
        let reply = aux_request::run(&mut plan, &request, context, &Cancellation::new()).await.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let HostReply::Llm(Ok(output)) = reply else { panic!("{id}: {reply:?}") };
        assert_eq!(output.texts.iter().map(Text::as_unicode).collect::<Vec<_>>(), [row["result"]["outcome"]["result"].as_str()], "{id}");
        assert_eq!(page.requests(), [json!({"kind":"generateLocal","model":run["model"],"prompt":run["prompt"],"config":run["config"]})], "{id}");
    }
}

/// A send whose model and tokenizer run in the page.
fn page_model_send(model: &str, case: &Value) -> Harness {
    let (definitions, _) = buffered_oracle(PAGE_MODELS, PAGE_MODELS_EXPECTED);
    let mut settings = recorded_settings(&definitions, case, "http://127.0.0.1:9");
    settings["aiModel"] = json!(format!("hf:::{model}"));
    output_harness("http://127.0.0.1:9", &json!({"root":settings,"preset":preset_of(&settings),"character":case["character"],
        "messages":[{"role":"user","data":"Walk in slowly.","chatId":"message-a"}]}))
}

/// A block of data pasted into a message, which Claude's tokenizer counts only in pieces.
#[tokio::test]
async fn a_send_keeps_a_long_run_of_one_character() {
    let (definitions, _) = buffered_oracle(CUSTOMS, CUSTOMS_EXPECTED);
    let data = format!("Look:{}end.", "A".repeat(150_000));
    let server = serve(vec![Reply::Route(Arc::new(|request: &loopback::Request| Some(buffered_reply(&request.path))))]).await;
    let settings = recorded_settings(&definitions, &json!({"db":{"maxContext":100_000},"customModels":[{
        "id":"xcustom:::one","name":"One","internalId":"my-model","url":format!("{}/v1/chat/completions", server.origin),
        "key":"sk-synthetic-custom","params":"","format":0,"tokenizer":6,"flags":[]}]}), &server.origin);
    let mut preset = preset_of(&settings);
    preset["aiModel"] = json!("xcustom:::one");
    let mut harness = output_harness(&server.origin, &json!({"root":settings,"preset":preset,
        "messages":[{"role":"user","data":data,"chatId":"message-a"}]}));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body["messages"].as_array().unwrap().iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains(&data))));
}

#[tokio::test]
async fn a_send_counts_and_runs_its_model_in_the_page() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let model = "synthetic/send";
    let page = ModelPage::serve(model, |request| match request["kind"].as_str().unwrap() {
        "generateLocal" => Some(json!({"value":" The hall is"})),
        _ => word_ids(request),
    });
    let listener = "listenEdit('editOutput', function(id, s) return s .. ' ' .. getTokens(id, 'Hello friend'):await() end)";
    let mut harness = page_model_send(model, &json!({"db":{"autoContinueMinTokens":10},"character":{
        "triggerscript":[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":listener}]}]}}));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let reply = harness.messages().pop().unwrap();
    assert_eq!((&reply["data"], &reply["generationInfo"]["model"]), (&json!("The hall is 2"), &json!("hf:::synthetic/send")));
    // The four words of the stored reply, which has no final punctuation.
    assert_eq!(execution.result.unwrap().follow_up, Some(FollowUp::Continue { used_continue_tokens: 4, unfinished: true }));

    let requests = page.requests();
    assert!(requests.iter().all(|request| request["model"] == model));
    let run = requests.iter().position(|request| request["kind"] == "generateLocal").unwrap();
    assert!(requests[..run].iter().any(|request| request["text"].as_str().is_some_and(|text| text.contains("Walk in slowly."))));
    let prompt = requests[run]["prompt"].as_str().unwrap();
    assert!(prompt.contains("<|im_start|>user\nWalk in slowly.<|im_end|>\n") && prompt.ends_with("<|im_start|>assistant\n"), "{prompt}");
    let counted: Vec<_> = requests[run + 1..].iter().map(|request| (&request["kind"], &request["text"])).collect();
    let count = json!("tokenizeLocal");
    assert_eq!(counted, [(&count, &json!("Hello friend")), (&count, &json!("The hall is 2"))]);
}

#[tokio::test]
async fn a_page_model_that_gives_no_reply_ends_its_send_after_one_run() {
    for (model, answer, message) in [
        ("synthetic/throws", Some(json!({"error":"Synthetic failure"})), Some("Synthetic failure")),
        ("synthetic/reloads", None, Some("Local model request failed")),
        ("synthetic/stops", None, None),
    ] {
        let page = ModelPage::serve(model, move |request| if request["kind"] == "generateLocal" { answer.clone() } else { word_ids(request) });
        let mut harness = page_model_send(model, &json!({"db":{"requestRetrys":2}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let before = harness.messages();
        let task = harness.execute(ready);
        page.until_asked("generateLocal").await;
        match model {
            "synthetic/reloads" => page.queue.reset(),
            "synthetic/stops" => assert_eq!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live),
            _ => {}
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if message.is_some() { Phase::Failed } else { Phase::Cancelled }, "{model}: {execution:?}");
        if let Some(message) = message {
            let shown = execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap();
            assert_eq!(String::from_utf16(shown).unwrap(), message, "{model}");
        }
        assert_eq!(harness.messages(), before, "{model}");
        assert_eq!(page.requests().iter().filter(|request| request["kind"] == "generateLocal").count(), 1, "{model}");
    }
}

#[tokio::test]
async fn a_prompt_the_page_does_not_count_ends_its_send() {
    // A user Stop lets the count finish, as it does for one over HTTP. A hard one leaves it.
    for (model, reason) in [("synthetic/stopped", CancelReason::User), ("synthetic/edited", CancelReason::Edit)] {
        let answering = Arc::new(AtomicBool::new(false));
        let ready = answering.clone();
        let page = ModelPage::serve(model, move |request| if ready.load(Ordering::Acquire) { word_ids(request) } else { None });
        let mut harness = page_model_send(model, &json!({}));
        let ticket = harness.reserve();
        let preparing = harness.preparing(&ticket);
        page.until_asked("tokenizeLocal").await;
        service::cancel_generation_for(&mut harness.store, &ticket, reason).unwrap();
        if reason == CancelReason::User {
            answering.store(true, Ordering::Release);
            page.answer_open(word_ids);
        }
        let stopped = prepared(preparing).await.unwrap();
        assert!(matches!(&stopped, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled), "{model}: {stopped:?}");
        assert!(page.requests().iter().all(|request| request["kind"] == "tokenizeLocal"), "{model}");
    }

    let page = ModelPage::serve("synthetic/untokenized", |_| Some(json!({"error":"Synthetic failure"})));
    let mut harness = page_model_send("synthetic/untokenized", &json!({}));
    let ticket = harness.reserve();
    let failed = harness.prepare(&ticket).await.unwrap();
    assert!(matches!(&failed, ReadyPreparation::Failed { error: Refusal::Tokenizer(code), .. } if code == "page_model_failed"), "{failed:?}");
    assert!(page.requests().iter().all(|request| request["kind"] == "tokenizeLocal"));
}
