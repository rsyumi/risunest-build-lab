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
fn records(settings: &Json) -> Json {
    let mut preset = json!({});
    for (key, value) in settings.as_object().unwrap() {
        if let Some((_, name)) = MIRRORS.iter().find(|(field, _)| field == key) { preset[*name] = value.clone(); }
    }
    json!({"root": settings, "preset": preset})
}

fn snapshot(settings: &Json) -> (tempfile::TempDir, PreparationSnapshot) {
    let (directory, mut store, intent) = stored(&database(&records(settings)));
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
    resolve("memory", Overrides { no_multi_gen: true, ..Default::default() }, &snapshot, &db, host, AGENT)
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
        CompatibleProvider::TextTemplate(_) | CompatibleProvider::NovelAi(_) | CompatibleProvider::NovelList(_) | CompatibleProvider::LegacyInstruct(_)
            | CompatibleProvider::Echo(_) | CompatibleProvider::Cohere(_) | CompatibleProvider::Plugin(_) => unreachable!("`resolve` refuses these families"),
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

fn page_request(id: &str, revision: i64, mode: &str, messages: &Json, options: &Json) -> super::Request {
    serde_json::from_value(json!({
        "requestId": id, "mode": mode, "expectedRevision": revision, "messages": messages, "options": options,
        "characterId": "character", "conversationId": "conversation",
        "host": { "timeZone": { "transitions": [[0, 0]], "end": 1000 }, "regexExcluded": false }
    })).unwrap()
}

#[tokio::test]
async fn web_requests_replay_the_typescript_attempts_and_results() {
    let fixture: Json = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/aux-request.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let mut settings = fixture["defaults"].clone();
        for (key, value) in case["settings"].as_object().unwrap() { settings[key] = value.clone(); }
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let mut options = case["options"].clone();
        if matches!(id, "suggestion" | "image-prompt") { options["hasCurrentChar"] = json!(true); }
        if case["direct"] == true { options["direct"] = json!(true); }
        else if settings["banCharacterset"].is_array() { options["banCharacterset"] = settings["banCharacterset"].clone(); }
        let request = page_request(id, intent.target.expected_revision, case["mode"].as_str().unwrap(), &case["messages"], &options);
        let registration = super::Registration::start(id).unwrap();
        let prepared = request.capture(&mut store, AGENT).unwrap();
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(response) => {
                let refusal = serde_json::to_value(response).unwrap();
                if let Some(reason) = case.get("unsupported") {
                    assert_eq!(refusal, json!({"unsupported":reason}), "{id}");
                } else {
                    assert_eq!(refusal, case["result"], "{id}");
                    assert_eq!(case["requests"], json!([]), "{id}");
                }
                continue;
            }
        };
        assert!(case.get("unsupported").is_none(), "{id}: expected static refusal");
        let server = serve(|_, _| if case["cancel"] == "during" { vec![Reply::HoldHeaders] } else {
            case["replies"].as_array().unwrap().iter().map(|reply| {
                respond(&format!("{} Fixture", reply["status"]), &[("Content-Type", "application/json")],
                    vec![serde_json::to_vec(&reply["body"]).unwrap()], End::Finish)
            }).collect()
        }).await;
        for target in &mut prepared.plan.targets {
            match &mut target.attempt {
                super::Attempt::Compatible(provider) => point(provider, &server.origin),
                super::Attempt::Thrown(_) => {}
                super::Attempt::Ollama(_) => panic!("{id}: unexpected Ollama request"),
            }
        }
        if case["cancel"] == "before" { super::cancel(id.into()); }
        let response = tokio::time::timeout(Duration::from_secs(30), async {
            let pending = prepared.execute(&registration.cancel);
            tokio::pin!(pending);
            if case["cancel"] == "during" {
                tokio::select! {
                    _ = server.seen() => super::cancel(id.into()),
                    _ = &mut pending => panic!("{id}: settled before cancellation"),
                }
            }
            pending.await
        }).await.unwrap_or_else(|_| panic!("{id}: request did not settle"));
        let captured = server.requests();
        let sent = case["requests"].as_array().unwrap();
        assert_eq!(captured.len(), sent.len(), "{id}: request count");
        for (index, (actual, expected)) in captured.iter().zip(sent).enumerate() {
            let body: Json = serde_json::from_slice(&actual.body).unwrap();
            let request = json!({ "method": actual.method, "path": actual.path, "body": body });
            assert_eq!(numbers_as_f64(&request), numbers_as_f64(expected), "{id}: request {index}");
        }
        let expected = if let Some(thrown) = case.get("thrown") { json!({"type":"fail","result":thrown,"thrown":true}) }
            else { case["result"].clone() };
        assert_eq!(serde_json::to_value(response).unwrap(), expected, "{id}");
    }
}

#[test]
fn web_requests_refuse_unserved_options_and_only_selected_request_hooks() {
    let lua = json!({"type":"start","effect":[{"type":"triggerlua","code":"listenEdit('editRequest', function(id, data) return data end)"}]});
    let request = json!({"type":"request","effect":[{"type":"v2SetVar"}]});
    let cases = [
        ("explicit tools", json!({}), json!({"hasTools":true}), json!({}), json!({}), "tools"),
        ("stream", json!({"useStreaming":true}), json!({"useStreaming":true}), json!({}), json!({}), "useStreaming"),
        ("forced stream", json!({}), json!({"forceStreaming":true}), json!({}), json!({}), "useStreaming"),
        ("schema", json!({}), json!({"hasSchema":true}), json!({}), json!({}), "jsonSchema"),
        ("stored schema", json!({"jsonSchemaEnabled":true}), json!({}), json!({}), json!({}), "jsonSchema"),
        ("custom flags", json!({"enableCustomFlags":true}), json!({}), json!({}), json!({}), "customFlags"),
        ("multiple choices", json!({"genTime":2}), json!({}), json!({}), json!({}), "multiGen"),
        ("stale ban", json!({"banCharacterset":["Latin"]}), json!({}), json!({}), json!({}), "banCharacterset"),
        ("unknown script", json!({"banCharacterset":["NotAScript"]}), json!({"banCharacterset":["NotAScript"]}), json!({}), json!({}), "banCharacterset"),
        ("unwired model", json!({"subModel":"novelai"}), json!({}), json!({}), json!({}), "model"),
        ("unwired NovelList", json!({"subModel":"novellist"}), json!({}), json!({}), json!({}), "model"),
        ("before", json!({}), json!({}), json!({"replacerBeforeRequest":1}), json!({}), "plugins"),
        ("after", json!({}), json!({}), json!({"replacerAfterRequest":1}), json!({}), "plugins"),
        ("interceptor", json!({}), json!({}), json!({"bodyIntercepters":1}), json!({}), "plugins"),
        ("plugin MCP", json!({}), json!({}), json!({"mcpIds":["plugin:aux"]}), json!({}), "tools"),
        ("stale direct model", json!({}), json!({"direct":true,"expectedModel":"pluginmodel:::live","blockPlugins":true}),
            json!({}), json!({}), "model"),
        ("direct custom", json!({}), json!({"direct":true,"staticModel":"custom","blockPlugins":true}), json!({}), json!({}), "model"),
        ("direct Ollama formatting", json!({"enableCustomFlags":true,"customFlags":[]}),
            json!({"direct":true,"staticModel":"ollama-hosted"}), json!({}), json!({}), "customFlags"),
        ("direct interceptor", json!({}), json!({"direct":true,"expectedModel":"gpt4o"}), json!({"bodyIntercepters":1}), json!({}), "plugins"),
        ("direct skips outer hooks", json!({}), json!({"direct":true,"expectedModel":"gpt4o"}),
            json!({"mcpIds":["plugin:aux"],"replacerBeforeRequest":1,"replacerAfterRequest":1}), json!({"triggerscript":[request,lua]}), ""),
        ("card trigger", json!({}), json!({}), json!({}), json!({"triggerscript":[request]}), "triggers"),
        ("card Lua", json!({}), json!({}), json!({}), json!({"triggerscript":[lua]}), "lua-edit-request"),
        ("module MCP", json!({"modules":[{"id":"m","mcp":{"url":"internal:dice"}}],"enabledModules":["m"]}),
            json!({}), json!({}), json!({}), "tools"),
        ("module Lua", json!({"modules":[{"id":"m","trigger":[lua]}]}), json!({}), json!({}), json!({"modules":["m"]}), "lua-edit-request"),
        ("module trigger", json!({"modules":[{"id":"m","trigger":[request]}],"moduleIntergration":"m"}),
            json!({}), json!({}), json!({}), "triggers"),
        ("inactive module", json!({"modules":[{"id":"m","trigger":[request,lua]}]}), json!({}), json!({}), json!({}), ""),
    ];
    for (label, patch, options, plugins, card, expected) in cases {
        let mut settings = json!({"subModel":"gpt4o","openAIKey":"synthetic"});
        settings.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
        let mut database_patch = records(&settings);
        database_patch["character"] = card;
        let (_directory, mut store, intent) = stored(&database(&database_patch));
        let mut request = page_request(label, intent.target.expected_revision, "submodel", &json!([{"role":"user","content":"Hi"}]), &options);
        let mut report = json!(PluginCapture { settled: true, ..Default::default() });
        report.as_object_mut().unwrap().extend(plugins.as_object().unwrap().clone());
        request.host.plugins = Some(serde_json::from_value(report).unwrap());
        let refusal = request.capture(&mut store, AGENT).unwrap().err().map(|r| serde_json::to_value(r).unwrap());
        assert_eq!(refusal, (!expected.is_empty()).then(|| json!({"unsupported":expected})), "{label}");
    }
}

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
                let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, hypa_v3: false };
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
        ("unwired fallback", &openai, json!({"fallbackModels":{"memory":["gpt4om","novelai"],"emotion":[],"translate":[],"otherAx":[],"model":[]}}), None, "memory-model"),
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
        ("Claude batch stream", &anthropic, json!({"claudeBatching":true}), None, "useStreaming"),
    ];
    for (label, fixture, patch, host, expected) in cases {
        assert_eq!(plan(&settings(fixture, &patch), host.as_ref()).err(), Some(PreparationError::Unsupported(expected.into())), "{label}");
    }
    // Without the patch each family resolves to its native request.
    for fixture in [&openai, &anthropic] {
        assert!(plan(&settings(fixture, &json!({})), None).unwrap().provider_mut().is_some());
    }
    // The memory target determines batching eligibility independently of the main model.
    let bedrock = "anthropic.claude-opus-4-6-v1";
    let mut summary = plan(&settings(&anthropic, &json!({"subModel": bedrock, "claudeBatching": true,
        "claudeAPIKey": "synthetic-id:synthetic-secret:us-east-1"})), None).unwrap();
    let Some(CompatibleProvider::Anthropic(config)) = summary.provider_mut() else { panic!("expected Bedrock Claude") };
    assert_eq!(config.model_label(), bedrock);
    // Loading the database gives a nullish subModel the default model, which a preset without one keeps.
    let mut absent = openai["settings"].clone();
    absent.as_object_mut().unwrap().remove("subModel");
    let mut default = plan(&absent, None).unwrap();
    let Some(CompatibleProvider::Gemini(config)) = default.provider_mut() else { panic!("expected the default Gemini model") };
    assert_eq!(config.model_label(), "gemini-3-flash-preview");
}

#[tokio::test]
async fn direct_ollama_preserves_literal_text_and_reports_the_selected_model() {
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
        vec![br#"{"message":{"content":"Accepted"}}"#.to_vec()], End::Finish)]).await;
    let settings = json!({"ollamaURL":server.origin, "ollamaModel":"synthetic", "useStreaming":true, "jsonSchemaEnabled":true});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let messages = json!([{"role":"user","content":"\u{e9b8}literal\u{e9b9}"}]);
    let request = page_request("direct-ollama", intent.target.expected_revision, "model", &messages,
        &json!({"direct":true,"staticModel":"ollama-hosted","blockPlugins":true}));
    let prepared = request.capture(&mut store, AGENT).unwrap().unwrap_or_else(|r| panic!("{}", serde_json::to_value(r).unwrap()));
    let response = prepared.execute(&Cancellation::new()).await;
    assert_eq!(serde_json::to_value(response).unwrap(), json!({"type":"success","result":"Accepted","model":"ollama-hosted"}));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body: Json = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["messages"], messages);
    assert_eq!(body["stream"], false);
}

#[tokio::test]
async fn hypa_v3_ollama_http_throw_never_sends_the_summary_to_a_fallback() {
    let fixture = fixture("openai");
    let server = serve(|_, _| vec![respond("400 Bad Request", &[("Content-Type", "application/json")],
        vec![br#"{"error":"synthetic"}"#.to_vec()], End::Finish)]).await;
    let mut plan = plan(&settings(&fixture, &json!({
        "fallbackModels":{"memory":["ollama-hosted","gpt4o"]}, "ollamaURL":server.origin, "ollamaModel":"synthetic"
    })), None).unwrap();
    for target in &mut plan.targets {
        if let super::Attempt::Compatible(provider) = &mut target.attempt { point(provider, &server.origin); }
    }
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, hypa_v3: true };
    let result = run(&mut plan, &request(&fixture, &budget), context, &Cancellation::new()).await.unwrap();
    assert_eq!(server.requests().len(), 1);
    let HostReply::Llm(Err(failure)) = result else { panic!("{result:?}") };
    assert_eq!(failure.category, FailureCategory::Http);
    assert_eq!(failure.http_status, Some(400));
    assert_eq!(text(failure.sdk_message.as_ref().unwrap()), "synthetic");
}

async fn script_request(family: &str, origin: &str) -> HostReply {
    let fixture = fixture(match family { "ollama" | "custom" => "openai", _ => family });
    let mut settings = settings(&fixture, &json!({
        "ollamaURL":origin, "ollamaModel":"synthetic", "banCharacterset":["Hangul"],
        "fallbackModels":{"submodel":["","ollama-hosted"]}, "fallbackWhenBlankResponse":true,
    }));
    if family == "ollama" { settings["subModel"] = json!("ollama-hosted"); }
    if family == "custom" {
        settings["openAIKey"] = json!("synthetic-main-key");
        settings["subModel"] = json!("xcustom:::script");
        settings["customModels"] = json!([{"id":"xcustom:::script", "internalId":"synthetic-script", "format":0,
            "key":"", "url":format!("{origin}/v1/chat/completions"), "flags":[], "params":""}]);
    }
    let (_directory, snapshot) = snapshot(&settings);
    let db = effective_settings(&snapshot).unwrap();
    let options = Overrides { no_multi_gen: true, use_streaming: true, ..Default::default() };
    let mut plan = super::resolve_script("submodel", options, &snapshot, &db, None, AGENT).unwrap();
    if family != "custom" {
        if let Some(provider) = plan.provider_mut() { point(provider, origin); }
    }
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let mut request = request(&fixture, &budget);
    request.mode = Text::from_str("submodel", &budget).unwrap();
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, hypa_v3: false };
    run(&mut plan, &request, context, &Cancellation::new()).await.unwrap()
}

#[tokio::test]
async fn script_aux_collects_provider_streams_once() {
    for family in ["custom", "anthropic", "gemini", "ollama"] {
        let parts = ["Synthetic ", "답변"].into_iter().enumerate().map(|(index, content)| {
            let frame = match family {
                "anthropic" => json!({"type":"content_block_delta","delta":{"type":"text_delta","text":content}}),
                "gemini" => json!({"candidates":[{"content":{"parts":[{"text":content}]}}]}),
                "ollama" => return format!("{}\n", json!({"message":{"content":content},"done":index == 1})).into_bytes(),
                _ => json!({"choices":[{"index":0,"delta":{"content":content}}]}),
            };
            format!("data: {frame}\n\n").into_bytes()
        }).collect();
        let mime = if family == "ollama" { "application/x-ndjson" } else { "text/event-stream" };
        let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", mime)], parts, End::Finish)]).await;
        let result = script_request(family, &server.origin).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{family}: a stream bypasses buffered character bans");
        let sent = &requests[0];
        let body: Json = serde_json::from_slice(&sent.body).unwrap();
        if family == "gemini" { assert!(sent.path.contains(":streamGenerateContent")); }
        else { assert_eq!(body["stream"], true, "{family}"); }
        if family == "custom" {
            assert_eq!(sent.header("authorization"), Some("Bearer"));
            assert_eq!(body["model"], "synthetic-script");
        }
        let HostReply::Llm(Ok(output)) = result else { panic!("{family}: {result:?}") };
        assert_eq!(output.shape, risunest_ir::provider::OutputShape::Streamed, "{family}");
        assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), ["Synthetic 답변"], "{family}");
    }
}

#[tokio::test]
async fn script_aux_never_replays_a_broken_stream() {
    let partial = json!({"choices":[{"index":0,"delta":{"content":"Partial"}}]});
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "text/event-stream")],
        vec![format!("data: {partial}\n\n").into_bytes()], End::Reset)]).await;
    let result = script_request("openai", &server.origin).await;
    assert_eq!(server.requests().len(), 1, "a failed stream read must not retry or advance to Ollama");
    assert!(matches!(result, HostReply::Failed { .. }), "{result:?}");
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
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, hypa_v3: false };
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
    let anthropic = BufferedAttempts::Anthropic { rule: attempts(true), tries: 2.0 };
    assert_eq!(anthropic.fallback_wait_ms(true), 1000);
    assert_eq!(anthropic.fallback_wait_ms(false), 0);
    assert_eq!(BufferedAttempts::Gemini { rule: attempts(false), tries: 2.0 }.fallback_wait_ms(true), 0);
    // An offered reply is never sent again.
    for mut attempts in [BufferedAttempts::OpenAi { remaining: 1 }, BufferedAttempts::Anthropic { rule: attempts(false), tries: 0.0 },
        BufferedAttempts::Gemini { rule: attempts(false), tries: 0.0 }] {
        assert_eq!(attempts.after_failure(&failure(), false, true), Next::Stop);
    }
}
