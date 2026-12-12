use super::{resolve, run, AuxContext, AuxPlan, BufferedAttempts, Overrides};
use crate::native_generation::{
    anthropic_keepalive::tests::{Driven, REGISTERED_AT, TICK_MS},
    cbs::{HostCapture, PluginCapture},
    inputs::{effective_settings, PreparationError, PreparationSnapshot},
    ollama_decode::Cancellation,
    ollama_transport::{Failure, Stage},
    ollama_transport_tests::generation::loopback::{respond, serve, End, Reply},
    owner::{CompatibleProvider, OwnerLimits},
};
use crate::persistent_store::generation::preparation_tests::{database, stored};
use risunest_ir::{chat::{PromptMessage, Role}, provider::FailureCategory, stage::{HostReply, StageError, SubRequest}, Budget, Text, Value};
use risunest_providers::common::attempts::{AttemptRule, Next};
use risunest_records::preset::MIRRORS;
use serde_json::{json, Value as Json};
use std::{sync::{atomic::AtomicBool, Arc}, time::Duration};

const AGENT: &str = "Mozilla/5.0 (Synthetic RisuNest auxiliary test)";
const FIXTURES: [(&str, &str); 4] = [
    ("openai", include_str!("../../../tests/fixtures/native-generation/aux-memory-openai.json")),
    ("anthropic", include_str!("../../../tests/fixtures/native-generation/aux-memory-anthropic.json")),
    ("gemini", include_str!("../../../tests/fixtures/native-generation/aux-memory-gemini.json")),
    ("mistral", include_str!("../../../tests/fixtures/native-generation/aux-memory-mistral.json")),
];
// The native text of each failure whose TS text, which the fixture holds, the transports do not reproduce.
const DIFFERENCES: [(&str, &str); 3] = [
    ("openai/malformed-body", "Error: error in request:\"HTTP 200 returned invalid JSON: not json\""),
    ("anthropic/malformed-body", "HTTP 200 returned invalid JSON"),
    ("mistral/malformed-body", "Error: error in request:\"HTTP 200 returned invalid JSON: not json\""),
];

fn fixture(family: &str) -> Json {
    serde_json::from_str(FIXTURES.iter().find(|(name, _)| *name == family).unwrap().1).unwrap()
}

// The stored records of the database TS read: every setting in the root, and each preset mirror in the bound preset
// under its preset name, as `setPreset` would leave it.
fn snapshot(settings: &Json) -> (tempfile::TempDir, PreparationSnapshot) {
    let mut preset = json!({});
    for (key, value) in settings.as_object().unwrap() {
        if let Some((_, name)) = MIRRORS.iter().find(|(field, _)| field == key) { preset[*name] = value.clone(); }
    }
    let (directory, mut store, intent) = stored(&database(&json!({"root": settings, "preset": preset})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    (directory, snapshot)
}

fn settings(fixture: &Json, patch: &Json) -> Json {
    let mut settings = fixture["settings"].clone();
    for (key, value) in patch.as_object().into_iter().flatten() { settings[key] = value.clone(); }
    settings
}

fn plan(settings: &Json, host: Option<&HostCapture>) -> Result<AuxPlan, PreparationError> {
    let (_directory, snapshot) = snapshot(settings);
    let db = effective_settings(&snapshot).unwrap();
    resolve("memory", Overrides { no_multi_gen: true }, &snapshot, &db, host, AGENT)
}

fn budget() -> Budget { Budget::new(OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).unwrap() }

fn request(fixture: &Json, budget: &Budget) -> SubRequest {
    SubRequest { mode: Text::from_str("memory", budget).unwrap(), options: Value::Undefined,
        messages: fixture["messages"].as_array().unwrap().iter().map(|message| {
            let role = match message["role"].as_str().unwrap() { "user" => Role::User, "system" => Role::System, role => panic!("{role}") };
            PromptMessage::new(role, Text::from_str(message["content"].as_str().unwrap(), budget).unwrap())
        }).collect() }
}

fn reply(spec: &Json) -> Reply {
    respond(&format!("{} {}", spec["status"], spec["reason"].as_str().unwrap()), &[("Content-Type", spec["contentType"].as_str().unwrap())],
        vec![spec["body"].as_str().unwrap().as_bytes().to_vec()], End::Finish)
}

fn point(provider: &mut CompatibleProvider, origin: &str) {
    match provider {
        CompatibleProvider::OpenAiCompatible(config) => config.set_direct_test_url(format!("{origin}/v1/chat/completions")),
        CompatibleProvider::Anthropic(config) => config.set_direct_test_url(format!("{origin}/v1/messages")),
        CompatibleProvider::Gemini(config) => config.set_test_origin(origin),
        CompatibleProvider::Mistral(config) => config.set_test_origin(origin),
        CompatibleProvider::TextTemplate(_) | CompatibleProvider::NovelAi(_) | CompatibleProvider::LegacyInstruct(_)
            | CompatibleProvider::Echo(_) | CompatibleProvider::Cohere(_) => unreachable!("`resolve` refuses these families"),
    }
}

// The request bodies keep JavaScript numbers as f64, so fixture integers compare in that form.
fn numbers_as_f64(value: &Json) -> Json {
    match value {
        Json::Number(number) => serde_json::Number::from_f64(number.as_f64().unwrap()).map_or(Json::Null, Json::Number),
        Json::Array(values) => values.iter().map(numbers_as_f64).collect(),
        Json::Object(values) => Json::Object(values.iter().map(|(key, value)| (key.clone(), numbers_as_f64(value))).collect()),
        other => other.clone(),
    }
}

fn text(value: &Text) -> String { String::from_utf16(&value.units().collect::<Vec<_>>()).unwrap() }

// Each case runs `requestChatData(..., 'memory')` as TS ran it against the same provider replies: the same requests,
// in the same number, and the result TS returned or the error it threw.
#[tokio::test]
async fn memory_summaries_replay_the_typescript_request_chat_data_oracle() {
    for (family, _) in FIXTURES {
        let fixture = fixture(family);
        for row in fixture["cases"].as_array().unwrap() {
            let id = format!("{family}/{}", row["id"].as_str().unwrap());
            let mut plan = plan(&settings(&fixture, &row["settings"]), None).unwrap_or_else(|error| panic!("{id}: {error:?}"));
            let expected = &row["expected"];
            if expected["outcome"]["kind"] == "thrown" && expected["requests"].as_array().unwrap().is_empty() {
                assert_eq!(plan.thrown().as_deref(), expected["outcome"]["message"].as_str(), "{id}");
            }
            let cancel_in_flight = row["lifecycle"] == "caller-cancel-inflight";
            let server = serve(|_, _| if cancel_in_flight { vec![Reply::HoldHeaders] }
                else { row["replies"].as_array().unwrap().iter().map(reply).collect() }).await;
            if let Some(provider) = plan.provider_mut() { point(provider, &server.origin); }
            let driven = row.get("keepAliveTicks").map(|_| Driven::new(&server.origin, REGISTERED_AT));
            let budget = budget();
            let user = Text::from_str("Synthetic user", &budget).unwrap();
            let request = request(&fixture, &budget);
            let cancel = Cancellation::new();
            let retained = budget.owned_bytes();
            let result = tokio::time::timeout(Duration::from_secs(30), async {
                let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, hypa_v3: false };
                let pending = run(&mut plan, &request, context, &cancel);
                tokio::pin!(pending);
                if cancel_in_flight {
                    tokio::select! {
                        _ = server.seen() => cancel.cancel(),
                        result = &mut pending => panic!("{id}: settled before the cancel: {result:?}"),
                    }
                }
                pending.await
            }).await.unwrap_or_else(|_| panic!("{id}: external completion guard expired"));
            let reply = result.unwrap_or_else(|error| panic!("{id}: {error:?}"));
            let outcome = &expected["outcome"];
            match (&reply, outcome["kind"].as_str().unwrap(), outcome["type"].as_str()) {
                (HostReply::Llm(Ok(output)), "resolved", Some("success")) => {
                    assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), [outcome["result"].as_str().unwrap()], "{id}");
                }
                (HostReply::Llm(Err(failure)), "resolved", Some("fail")) => {
                    let message = text(failure.sdk_message.as_ref().unwrap());
                    let native = DIFFERENCES.iter().find(|(case, _)| *case == id).map(|(_, native)| *native);
                    assert_eq!(message, native.unwrap_or_else(|| outcome["result"].as_str().unwrap()), "{id}");
                    assert!(failure.stage.is_none() || failure.category == FailureCategory::Cancelled, "{id}: {failure:?}");
                }
                (HostReply::Failed { message }, "thrown", _) => assert_eq!(text(message), outcome["message"].as_str().unwrap(), "{id}"),
                (reply, kind, kind_type) => panic!("{id}: {reply:?} where TS {kind} {kind_type:?}"),
            }
            let requests = server.requests();
            let sent = expected["requests"].as_array().unwrap();
            assert_eq!(requests.len(), sent.len(), "{id}");
            let kept;
            let mut pairs: Vec<_> = requests.iter().zip(sent).collect();
            // Retrieval caching keeps the summary request, and the interval sends it again on the ticks the observer does.
            if let Some(driven) = &driven {
                assert!(driven.holds_request(), "{id}: the summary kept no request");
                let mut fires = Vec::new();
                for tick in 1..=row["keepAliveTicks"].as_i64().unwrap() {
                    let (before, fired) = (server.requests().len(), driven.fires());
                    driven.tick_at(REGISTERED_AT + tick * TICK_MS).await;
                    if driven.fires() > fired {
                        driven.fires_ended(driven.fires()).await;
                        fires.push(json!({"tick": tick, "requests": server.requests().len() - before}));
                    }
                }
                assert_eq!(Json::Array(fires), expected["keepAlive"]["fires"], "{id}");
                kept = server.requests();
                let again = expected["keepAlive"]["requests"].as_array().unwrap();
                assert_eq!(kept.len(), requests.len() + again.len(), "{id}");
                pairs.extend(kept[requests.len()..].iter().zip(again));
            }
            for (captured, sent) in pairs {
                let url = reqwest::Url::parse(sent["url"].as_str().unwrap()).unwrap();
                let path = url.query().map_or_else(|| url.path().to_owned(), |query| format!("{}?{query}", url.path()));
                assert_eq!((captured.method.as_str(), captured.path.as_str()), ("POST", path.as_str()), "{id}");
                let body: Json = serde_json::from_slice(&captured.body).unwrap_or_else(|error| panic!("{id}: {error}"));
                assert_eq!(numbers_as_f64(&body), numbers_as_f64(&sent["body"]), "{id}");
            }
            if cancel_in_flight { server.client_closed().await; }
            drop(reply);
            assert_eq!(budget.owned_bytes(), retained, "{id}: request, transport and reply charges must release");
        }
    }
}

#[test]
fn auxiliary_custom_model_previews_exclude_the_main_key_and_use_the_submodel_format() {
    let fixture = fixture("openai");
    let id = "xcustom:::summarize";
    let url = "https://synthetic.invalid/v1/responses";
    let mut plan = plan(&settings(&fixture, &json!({"subModel":id, "openAIKey":"unused-global-key",
        "customModels":[{"id":id,"internalId":"synthetic-memory","url":url,"format":18,"flags":[],"params":""}]})), None).unwrap();
    let Some(CompatibleProvider::OpenAiCompatible(config)) = plan.provider_mut() else { panic!("expected a Responses request") };
    let budget = budget();
    let preview = crate::native_generation::openai_transport::preview(request(&fixture, &budget).messages, config, &budget).unwrap();
    let request: Json = serde_json::from_str(&text(&preview)).unwrap();
    assert_eq!(request["url"], url);
    assert_eq!(request["headers"]["Authorization"], "Bearer ");
    assert_eq!(request["body"]["model"], "synthetic-memory");
    assert!(request["body"]["input"].is_array());
}

// A summary request the native transports cannot send as TS would is refused when the send is reserved, by name.
#[test]
fn memory_summary_plans_refuse_what_the_native_requests_do_not_reproduce() {
    let (openai, anthropic) = (fixture("openai"), fixture("anthropic"));
    let stamp: i64 = 1_700_000_000_000;
    let host = |plugins: PluginCapture| {
        let mut host = HostCapture::new(vec![(stamp, 0)], stamp + 86_400_000);
        host.plugins = Some(PluginCapture { settled: true, ..plugins });
        host
    };
    let cases = [
        ("fallback list", &openai, json!({"fallbackModels":{"memory":["gpt4om"],"emotion":[],"translate":[],"otherAx":[],"model":[]}}), None, "memory-model"),
        ("unwired family", &openai, json!({"subModel":"novelai"}), None, "memory-model"),
        ("unwired separate model", &openai, json!({"seperateModelsForAxModels":true,
            "seperateModels":{"memory":"novelai","emotion":"","translate":"","otherAx":""}}), None, "memory-model"),
        ("Ollama Cloud", &openai, json!({"subModel":"ollama-cloud"}), None, "memory-model"),
        ("chat template model", &openai, json!({"subModel":"ooba"}), None, "memory-model"),
        ("Cohere model", &openai, json!({"subModel":"cohere-command-r"}), None, "memory-model"),
        ("request replacer", &openai, json!({}), Some(host(PluginCapture { replacer_before_request: 1, ..Default::default() })), "memory-request-hooks"),
        ("reply replacer", &openai, json!({}), Some(host(PluginCapture { replacer_after_request: 1, ..Default::default() })), "memory-request-hooks"),
        ("body interceptor", &openai, json!({}), Some(host(PluginCapture { body_intercepters: 1, ..Default::default() })), "plugins"),
        ("cipher chat", &openai, json!({"cipherChat":true}), None, "cipherChat"),
        ("JSON schema", &openai, json!({"jsonSchemaEnabled":true}), None, "jsonSchema"),
        ("Ollama parameters", &openai, json!({"subModel":"ollama-hosted","applyAdditionalParamsToAll":true,
            "additionalParams":[["temperature","1"]]}), None, "additionalParams"),
        ("Claude batching", &anthropic, json!({"claudeBatching":true}), None, "claudeBatching"),
    ];
    for (label, fixture, patch, host, expected) in cases {
        assert_eq!(plan(&settings(fixture, &patch), host.as_ref()).err(), Some(PreparationError::Unsupported(expected.into())), "{label}");
    }
    // Without the patch each family resolves to its native request.
    for fixture in [&openai, &anthropic] {
        assert!(plan(&settings(fixture, &json!({})), None).unwrap().provider_mut().is_some());
    }
    // Loading the database gives a nullish subModel the default model, which a preset without one keeps.
    let mut absent = openai["settings"].clone();
    absent.as_object_mut().unwrap().remove("subModel");
    let mut default = plan(&absent, None).unwrap();
    let Some(CompatibleProvider::Gemini(config)) = default.provider_mut() else { panic!("expected the default Gemini model") };
    assert_eq!(config.model_label(), "gemini-3-flash-preview");
}

#[tokio::test]
async fn memory_summary_plan_serves_only_its_own_mode() {
    let fixture = fixture("openai");
    let mut plan = plan(&settings(&fixture, &json!({})), None).unwrap();
    let server = serve(|_, _| Vec::new()).await;
    point(plan.provider_mut().unwrap(), &server.origin);
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let mut request = request(&fixture, &budget);
    request.mode = Text::from_str("emotion", &budget).unwrap();
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, hypa_v3: false };
    let result = run(&mut plan, &request, context, &Cancellation::new()).await;
    assert!(matches!(result, Err(StageError::Invalid(ref name)) if name == "aux-request-mode"), "{result:?}");
    assert!(server.requests().is_empty());
}

// `requestChatData` counts a server error as half an attempt under `antiServerOverloads`, and waits a second after a
// Gemini server error before it decides whether to try again.
#[test]
fn buffered_attempts_count_server_errors_as_request_chat_data_does() {
    let failure = || Failure::Provider { category: "http", stage: Stage::Headers, detail: None, status: Some(503), message: None, prefix: None };
    let attempts = |half_on_overload| AttemptRule { request_retrys: 1.0, half_on_overload };
    // After each failure: the wait taken whatever comes next, and what comes next.
    let sequence = |mut attempts: BufferedAttempts, overloaded: bool| {
        let mut sequence = Vec::new();
        loop {
            let wait = attempts.overload_wait_ms(overloaded);
            let next = attempts.after_failure(&failure(), overloaded, false);
            sequence.push((wait, next));
            if next == Next::Stop { break sequence; }
        }
    };
    let (retry, stop) = (|wait_ms| Next::Retry { wait_ms }, Next::Stop);
    assert_eq!(sequence(BufferedAttempts::Anthropic { rule: attempts(false), tries: 0.0 }, true), [(0, retry(1000)), (0, stop)]);
    assert_eq!(sequence(BufferedAttempts::Anthropic { rule: attempts(true), tries: 0.0 }, true),
        [(0, retry(1000)), (0, retry(1000)), (0, stop)]);
    assert_eq!(sequence(BufferedAttempts::Gemini { rule: attempts(false), tries: 0.0 }, true), [(1000, retry(0)), (1000, stop)]);
    assert_eq!(sequence(BufferedAttempts::Gemini { rule: attempts(false), tries: 0.0 }, false), [(0, retry(0)), (0, stop)]);
    assert_eq!(sequence(BufferedAttempts::OpenAi { remaining: 1 }, false), [(0, retry(0)), (0, stop)]);
    // An offered reply is never sent again.
    for mut attempts in [BufferedAttempts::OpenAi { remaining: 1 }, BufferedAttempts::Anthropic { rule: attempts(false), tries: 0.0 },
        BufferedAttempts::Gemini { rule: attempts(false), tries: 0.0 }] {
        assert_eq!(attempts.after_failure(&failure(), false, true), Next::Stop);
    }
}
