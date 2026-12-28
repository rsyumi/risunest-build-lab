use super::{resolve, run, AuxContext, AuxPlan, BufferedAttempts, Overrides};
use crate::native_generation::{
    anthropic_keepalive::tests::{Driven, REGISTERED_AT, TICK_MS},
    cbs::{HostCapture, PluginCapture},
    host_port::{HostExchange, HostPort},
    inputs::{effective_settings, PreparationError, PreparationSnapshot},
    ollama_decode::Cancellation,
    ollama_transport::{Failure, Stage},
    ollama_transport_tests::generation::loopback::{respond, serve, End, Reply},
    owner::{copy_attempt_messages, CompatibleProvider, OwnerLimits},
};
use crate::persistent_store::generation::preparation_tests::{database, stored};
use risunest_ir::{chat::{Multimodal, MultimodalData, MultimodalKind, PromptMessage, Role}, provider::FailureCategory, stage::{HostReply, StageError, SubRequest}, Budget, Text, Value};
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

/// The sizes that `errors.requestTooLarge` tells the user, and the limits that keep them, as parts of the real ones.
pub(crate) const SIZE_PART: usize = 64;
pub(crate) const PROMISED_FILES: usize = 90 * 1024 * 1024 / SIZE_PART;
pub(crate) fn parted_limits() -> OwnerLimits {
    let mut limits = OwnerLimits::production();
    limits.transport.max_request_bytes /= SIZE_PART;
    limits.compat = parted(limits.compat);
    limits
}
fn parted(mut limits: risunest_ir::Limits) -> risunest_ir::Limits {
    for limit in [&mut limits.max_owned_bytes, &mut limits.max_json_bytes, &mut limits.max_text_units, &mut limits.max_work] { *limit /= SIZE_PART; }
    limits
}

fn request(fixture: &Json, budget: &Budget) -> SubRequest {
    SubRequest { mode: Text::from_str("memory", budget).unwrap(), options: Value::Undefined, collect_plugin_stream: false,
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
        CompatibleProvider::OpenAiCompatible(config) => config.set_direct_test_origin(origin),
        CompatibleProvider::Anthropic(config) => config.set_direct_test_url(format!("{origin}/v1/messages")),
        CompatibleProvider::Gemini(config) => config.set_test_origin(origin),
        CompatibleProvider::Mistral(config) => config.set_test_origin(origin),
        CompatibleProvider::NovelList(config) => config.set_test_origin(origin),
        CompatibleProvider::NovelAi(config) => config.set_test_origin(origin),
        CompatibleProvider::LegacyInstruct(config) => config.set_test_origin(origin),
        CompatibleProvider::Cohere(config) => config.set_test_origin(origin),
        CompatibleProvider::Echo(_) | CompatibleProvider::Plugin(_) | CompatibleProvider::BlockedPlugin(_)
            | CompatibleProvider::Unbuilt(_) => {}
        CompatibleProvider::TextTemplate(_) => panic!("template requests need an owned URL"),
    }
}

// The request bodies keep JavaScript numbers as f64, so fixture integers compare in that form.
pub(crate) fn numbers_as_f64(value: &Json) -> Json {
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

pub(crate) fn plugin_capture(plugin: &str) -> PluginCapture {
    let mut capture = PluginCapture { settled: true, ..Default::default() };
    if plugin != "missing" {
        capture.replacer_before_request = 1;
        capture.replacer_after_request = 1;
    }
    match plugin {
        "hooks" => capture.body_intercepters = 1,
        "provider" => capture.aux_providers.push(serde_json::from_value(json!({"name":"synthetic","registered":true,
            "model":{"id":"pluginmodel:::synthetic","flags":[6]}})).unwrap()),
        "missing" => capture.aux_providers.push(serde_json::from_value(json!({"name":"missing","registered":false})).unwrap()),
        "throw" | "replacers" => {}
        other => panic!("unrecognized plugin: {other}"),
    }
    capture
}

// Compare the actual port offers with the inputs received by the TS hooks. Only the page adapter's
// wrapping of a provider result and the API v3 mode substitution happen outside the native request.
// The page lists its client once for the offer and again before each call.
fn risu_access_tape(case: &Json) -> Json {
    let event = |action: &str, in_round: bool, output: Json| {
        let mut input = json!({"kind":"mcp","entry":"internal:risuai","action":action});
        if in_round { input["finishOnStop"] = json!(true); }
        json!({"kind":"tool","input":input,"output":output})
    };
    let mut tape = vec![event("initialize", false, json!(true)), event("list", false, case["tools"].clone())];
    for call in case["toolCalls"].as_array().into_iter().flatten() {
        tape.extend([event("initialize", true, json!(true)), event("list", true, case["tools"].clone())]);
        tape.push(json!({"kind":"tool","output":call["result"],"input":{
            "kind":"mcp","entry":"internal:risuai","action":"call","name":call["name"],"arguments":call["arguments"]}}));
    }
    if let Some(alert) = case.get("alert") {
        tape.push(json!({"kind":"tool","output":null,"input":{"kind":"dialog","type":"error","msg":alert}}));
    }
    json!(tape)
}

/// A recorded interceptor call of a nested request and what the page answers. The reply to a buffered chat or Claude request
/// can ask for a tool, so that call can also return the edited original.
pub(crate) fn body_intercepter(event: &Json) -> (Json, Json) {
    let tool_round = matches!(event["mode"].as_str(), Some("openai_basic" | "anthropic_http"));
    let kind = if tool_round { "toolRoundIntercepter" } else { "bodyIntercepter" };
    let output = &event["output"];
    (json!({"kind":kind,"label":event["mode"],"body":event["input"]}), if tool_round { json!({"replacement":output}) } else { output.clone() })
}

pub(crate) async fn replay_plugins(port: &HostPort, case: &Json, mode: &str) {
    let consumer = uuid::Uuid::new_v4();
    let missing = json!([{"kind":"missing","output":case["result"]["result"]}]);
    let tools = risu_access_tape(case);
    let tape = match () {
        _ if case["id"] == "plugin-early-return" => &missing,
        _ if case["risuAccess"] == true => &tools,
        _ => &case["pluginTape"],
    };
    let tape = tape.as_array().unwrap();
    assert!(!tape.is_empty());
    for event in tape {
        let next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = next else { panic!("expected {event}, got {next:?}") };
        let call = &serde_json::to_value(next).unwrap()["call"];
        let mut output = event["output"].clone();
        let mut expected = match event["kind"].as_str().unwrap() {
            "before" => json!({"kind":"replacerBeforeRequest", "mode":event["mode"], "messages":event["input"]}),
            "after" => json!({"kind":"replacerAfterRequest", "mode":event["mode"], "text":event["input"]}),
            "body" => {
                let (call, answer) = body_intercepter(event);
                output = answer;
                call
            }
            "provider" => {
                let mut argument = event["input"].clone();
                assert_eq!(argument["mode"], "v3");
                argument["mode"] = json!(mode);
                let kind = if output["success"] == true { "success" } else { "fail" };
                output = json!({"kind":kind,"value":output["content"]});
                json!({"kind":"provider","name":"synthetic","argument":argument})
            }
            "tool" => event["input"].clone(),
            "missing" => {
                output = json!({"kind":"fail","value":output});
                json!({"kind":"provider","name":"missing","argument":null})
            }
            kind => panic!("unexpected event {kind}"),
        };
        if mode == "memory" {
            if event["mode"] != "model" { expected["preparing"] = json!(true); }
            else if matches!(event["kind"].as_str(), Some("before" | "after")) { expected["mainRequest"] = json!(true); }
        }
        assert_eq!(numbers_as_f64(call), numbers_as_f64(&expected), "{mode}: {event}");
        let reply = match event.get("error") {
            Some(error) => json!({"ok":false,"message":error}),
            None => json!({"ok":true,"value":output}),
        };
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
        let ack = port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
        assert!(matches!(ack, HostExchange::Idle), "{mode}: {ack:?}");
    }
}

/// The page stores the images of a reply, or fails to. Every image has a random id.
async fn store_images(port: &HostPort, case: &Json) -> Vec<String> {
    let consumer = uuid::Uuid::new_v4();
    let mut ids = Vec::new();
    for image in case["images"].as_array().unwrap() {
        let next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = next else { panic!("expected an image, got {next:?}") };
        let call = &serde_json::to_value(next).unwrap()["call"];
        assert_eq!((&call["kind"], &call["data"]), (&json!("storeInlay"), &image["data"]));
        ids.push(call["key"].as_str().unwrap().to_owned());
        let reply = match case.get("storeFailure") {
            Some(message) => json!({"ok":false,"message":message}),
            None => json!({"ok":true}),
        };
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
        port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    }
    ids
}

#[tokio::test]
async fn web_requests_replay_the_typescript_attempts_and_results() {
    const ELSEWHERE: [&str; 4] = ["profile-", "choices-", "claude-batch-", "image-reply"];
    replay_web_requests(|id| !ELSEWHERE.iter().any(|name| id.starts_with(name))).await;
}

#[tokio::test]
async fn web_requests_replay_choices_and_batches() {
    replay_web_requests(|id| id.starts_with("choices-") || id.starts_with("claude-batch-")).await;
}

#[tokio::test]
async fn web_requests_replay_image_replies() {
    replay_web_requests(|id| id.starts_with("image-reply")).await;
}

#[tokio::test]
async fn web_requests_replay_text_profiles() {
    replay_web_requests(|id| id.starts_with("profile-") && !id.starts_with("profile-cloud-") && !id.starts_with("profile-template")).await;
}

#[tokio::test]
async fn web_requests_replay_template_profiles() {
    replay_web_requests(|id| id.starts_with("profile-template")).await;
}

#[tokio::test]
async fn web_requests_replay_cloud_profiles() {
    replay_web_requests(|id| id.starts_with("profile-cloud-")).await;
}

async fn replay_web_requests(selected: fn(&str) -> bool) {
    let fixture: Json = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/aux-request.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    for required in [
        "schema-selected", "direct-schema-selected", "trigger-retry-reset", "request-listener",
        "image-translation-auto", "image-translation-manual", "image-translation-claude",
        "pp3-translate-provider", "pp3-submodel-custom", "pp3-submodel-retry", "pp3-submodel-throw", "plugin-early-return",
        "direct-finish-reason", "direct-multigen-chat", "direct-multigen-reasons", "direct-multigen-empty", "direct-multigen-responses", "direct-novellist", "direct-novellist-error", "direct-novellist-401",
        "direct-allowed", "direct-legacy-provider", "direct-media", "direct-image-address", "direct-foreign-messages", "script-foreign-roles", "stream-subtitle", "stream-turned-off", "stream-script", "script-images",
        "selected-mcp-module", "risu-access-chat", "risu-access-chat-follow-up-fails", "risu-access-claude", "risu-access-gemini",
        "choices-chat", "choices-unchanged", "choices-responses", "choices-novellist", "claude-batch-text", "claude-batch-errored",
        "claude-batch-canceled", "claude-batch-create-retry", "claude-batch-create-fail", "stream-fallback", "image-translation-kobold",
        "schema-without-character", "image-reply", "image-reply-direct", "image-reply-not-stored",
        "risu-access-not-offered", "tools-declared-chat", "tools-declared-direct", "tools-undeclared-claude", "tools-responses-search",
    ] {
        assert!(cases.iter().any(|case| case["id"] == required), "{required}");
    }
    let mut cases = cases.iter().filter(|case| selected(case["id"].as_str().unwrap())).peekable();
    assert!(cases.peek().is_some(), "no matching TypeScript auxiliary requests");
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let mut settings = fixture["defaults"].clone();
        for (key, value) in case["settings"].as_object().unwrap() { settings[key] = value.clone(); }
        let server = serve(|_, _| if case["cancel"] == "during" { vec![Reply::HoldHeaders] } else {
            case["replies"].as_array().unwrap().iter().map(|reply| {
                if let Some(frames) = reply["frames"].as_array() {
                    let parts = frames.iter().map(|frame| format!("data: {frame}\n\n").into_bytes()).collect();
                    return respond("200 Fixture", &[("Content-Type", "text/event-stream")], parts, End::Finish);
                }
                let body = reply["text"].as_str().map_or_else(|| serde_json::to_vec(&reply["body"]).unwrap(), |text| text.as_bytes().to_vec());
                respond(&format!("{} Fixture", reply["status"]), &[("Content-Type", "application/json")], vec![body], End::Finish)
            }).collect()
        }).await;
        if let Some(url) = settings.get_mut("koboldURL") {
            assert_eq!(*url, "https://synthetic-kobold.invalid", "{id}");
            *url = json!(server.origin);
        }
        if let Some(url) = settings.get_mut("textgenWebUIBlockingURL") {
            assert_eq!(*url, "https://synthetic-ooba.invalid/api", "{id}");
            *url = json!(format!("{}/api", server.origin));
        }
        let mut saved = settings.clone();
        // The page of a direct request can hold a choice count that is not saved yet.
        if case["direct"] == true { saved["genTime"] = json!(7); }
        let mut db = database(&records(&saved));
        db["personas"][0]["name"] = json!("Synthetic User");
        db["characters"][0]["name"] = json!("Synthetic Character");
        if let Some(context) = case.get("context") {
            db["characters"][0]["triggerscript"] = context["triggerscript"].clone();
            db["characters"][0]["chats"][0]["message"] = context["chat"]["message"].clone();
            db["characters"][0]["chats"][0]["scriptstate"] = context["chat"]["scriptstate"].clone();
        }
        let (_directory, mut store, intent) = stored(&db);
        let mut options = case["options"].clone();
        if case["acceptStream"] == true { options["acceptStream"] = json!(true); }
        if case["risuAccess"] == true { options["risuAccess"] = json!(true); }
        if matches!(id, "suggestion" | "image-prompt") { options["hasCurrentChar"] = json!(true); }
        if case["direct"] == true {
            options["direct"] = json!(true);
            options["genTime"] = if settings["genTime"].is_null() { json!(1) } else { settings["genTime"].clone() };
        } else if settings["banCharacterset"].is_array() { options["banCharacterset"] = settings["banCharacterset"].clone(); }
        let mode = case["mode"].as_str().unwrap();
        let mut request = page_request(id, intent.target.expected_revision, mode, &case["messages"], &options);
        let plugin = if id == "plugin-early-return" { Some("missing") } else { case["plugin"].as_str() };
        request.host.plugins = plugin.map(plugin_capture);
        if case["withoutCharacter"] == true { (request.character_id, request.conversation_id) = (None, None); }
        if let (true, Some(plugins)) = (request.options.direct, &mut request.host.plugins) {
            plugins.request_provider = plugins.aux_providers.pop();
        }
        let registration = super::Registration::start(id, request.needs_host() || case["images"].is_array()).unwrap();
        let prepared = request.capture(&mut store, AGENT).unwrap();
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(response) => {
                assert_eq!(serde_json::to_value(response).unwrap(), case["result"], "{id}");
                assert_eq!(case["requests"], json!([]), "{id}");
                assert!(server.requests().is_empty(), "{id}: static refusal");
                continue;
            }
        };
        let sent = case["requests"].as_array().unwrap();
        let cloud = settings["seperateModels"]["memory"] == "ollama-cloud";
        for target in &mut prepared.plan.targets {
            match &mut target.attempt {
                super::Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) if cloud =>
                    config.set_cloud_test_origin(&server.origin),
                super::Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) if id.starts_with("tools-") || id == "choices-responses" =>
                    config.set_direct_test_url(format!("{}{}", server.origin, sent[0]["path"].as_str().unwrap())),
                super::Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) if case["direct"] == true => {
                    let [request] = sent.as_slice() else { panic!("{id}: expected one direct OpenAI request") };
                    // The transport checks both the original URL and the loopback path against the selected format.
                    let path = request["path"].as_str().unwrap();
                    config.set_direct_test_url(format!("{}{path}", server.origin));
                }
                super::Attempt::Compatible(CompatibleProvider::Anthropic(config)) if cloud =>
                    config.set_cloud_test_origin(&server.origin),
                super::Attempt::Compatible(CompatibleProvider::Anthropic(config)) if config.is_batch() => {
                    config.set_direct_test_url(format!("{}/v1/messages", server.origin));
                    config.set_batch_test_timing(0, 0);
                }
                super::Attempt::Compatible(CompatibleProvider::TextTemplate(config)) => {
                    let messages = copy_attempt_messages(&prepared.request.messages, &prepared.budget).unwrap();
                    let preview = config.preview(messages, &prepared.budget).unwrap();
                    let request: Json = serde_json::from_str(&text(&preview)).unwrap();
                    let url = reqwest::Url::parse(request["url"].as_str().unwrap()).unwrap();
                    assert_eq!(url.origin().ascii_serialization(), server.origin, "{id}: template must target loopback");
                }
                super::Attempt::Compatible(provider) => {
                    if let Some(expected) = sent.first() {
                        let messages = || copy_attempt_messages(&prepared.request.messages, &prepared.budget).unwrap();
                        let preview = match &*provider {
                            CompatibleProvider::Cohere(config) => Some(config.preview(messages(), &prepared.budget)),
                            CompatibleProvider::NovelList(config) => Some(config.preview(messages(), &prepared.budget)),
                            _ => None,
                        };
                        if let Some(preview) = preview {
                            let request: Json = serde_json::from_str(&text(&preview.unwrap())).unwrap();
                            assert_eq!(request["url"], expected["url"], "{id}");
                        }
                    }
                    point(provider, &server.origin);
                }
                super::Attempt::BlockedPlugin(_) | super::Attempt::Thrown(_) => {}
                super::Attempt::Ollama(target) => target.cloud.as_mut().expect("Cloud request").use_loopback(&server.origin, None),
            }
        }
        if case["cancel"] == "before" { super::cancel(id.into()); }
        let (response, images) = tokio::time::timeout(Duration::from_secs(30), async {
            let pending = prepared.execute(&registration.cancel, registration.plugin_port.clone());
            tokio::pin!(pending);
            if case["cancel"] == "during" {
                tokio::select! {
                    _ = server.seen() => super::cancel(id.into()),
                    _ = &mut pending => panic!("{id}: settled before cancellation"),
                }
            }
            if let Some(port) = registration.plugin_port.as_ref() {
                tokio::join!(pending, async {
                    if case["images"].is_array() { return store_images(port, case).await; }
                    replay_plugins(port, case, mode).await;
                    Vec::new()
                })
            } else { (pending.await, Vec::new()) }
        }).await.unwrap_or_else(|_| panic!("{id}: request did not settle"));
        let captured = server.requests();
        assert_eq!(captured.len(), sent.len(), "{id}: request count");
        for (index, (actual, expected)) in captured.iter().zip(sent).enumerate() {
            let mut body: Json = if actual.body.is_empty() { Json::Null } else { serde_json::from_slice(&actual.body).unwrap() };
            // A batch names its only request with a random id.
            if let Some(name) = body.pointer_mut("/requests/0/custom_id") { *name = json!("synthetic"); }
            assert_eq!(actual.method, expected["method"], "{id}: method {index}");
            assert_eq!(actual.path, expected["path"], "{id}: path {index}");
            assert_eq!(numbers_as_f64(&body), numbers_as_f64(&expected["body"]), "{id}: body {index}");
            if let Some(headers) = expected.get("headers") {
                let mut wire = std::collections::BTreeMap::new();
                for (name, value) in headers.as_object().unwrap() {
                    let value = value.as_str().unwrap().trim();
                    assert!(wire.insert(name.to_ascii_lowercase(), value).is_none(), "{id}: duplicate {name}");
                }
                let browser = "anthropic-dangerous-direct-browser-access";
                assert_eq!(wire.remove(browser), (id == "profile-cloud-anthropic").then_some("true"), "{id}: {browser}");
                assert_eq!(actual.header(browser), None, "{id}: {browser}");
                // happy-dom keeps only Kobold's lowercase field. Fetch combines it with globalFetch's JSON default.
                if matches!(id, "profile-template" | "profile-template-noretry") {
                    let captured = wire.insert("content-type".into(), "application/json, application/json");
                    assert_eq!(captured, Some("application/json"), "{id}: captured content-type");
                }
                for name in ["authorization", "x-api-key", "api-key"] {
                    assert!(actual.header(name) == wire.remove(name), "{id}: {name}");
                }
                for (name, value) in wire {
                    assert_eq!(actual.header(&name), Some(value), "{id}: {name}");
                }
            }
        }
        let expected = if let Some(thrown) = case.get("thrown") { json!({"type":"fail","result":thrown,"thrown":true}) }
            else {
                let mut result = case["result"].clone();
                // The page answers `false` for a plugin that leaves the retry open, which a native reply leaves out.
                if result["noRetry"] == false { result.as_object_mut().unwrap().remove("noRetry"); }
                // No caller in the app reads why the model ended its reply, so only the reply for a plugin says it.
                if case["direct"] != true {
                    if let Some(fields) = result.as_object_mut() { fields.retain(|name, _| !matches!(name.as_str(), "finishReason" | "finishReasons")); }
                }
                result
            };
        let response = images.iter().enumerate().fold(serde_json::to_string(&response).unwrap(),
            |text, (index, key)| text.replace(key, &format!("image-{index}")));
        assert_eq!(serde_json::from_str::<Json>(&response).unwrap(), expected, "{id}");
    }
}

#[tokio::test]
async fn image_translation_reads_the_whole_reply_and_ignores_the_stored_schema() {
    let fixture: Json = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/aux-request.json")).unwrap();
    let case = fixture["cases"].as_array().unwrap().iter().find(|row| row["id"] == "image-translation-manual").unwrap();
    let mut settings = fixture["defaults"].clone();
    settings["subModel"] = json!("gpt4om");
    settings["jsonSchemaEnabled"] = json!(true);
    settings["jsonSchema"] = json!("interface Ignored {\n    {{axmodel}}: string;\n}");
    settings["extractJson"] = json!("translation");
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let options = case["options"].clone();
    let request = page_request("image-extract", intent.target.expected_revision, "translate", &case["messages"], &options);
    let mut prepared = request.capture(&mut store, AGENT).unwrap()
        .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
    let result = json!({"content":"Tide","translation":"Marée"});
    let reply = json!({"choices":[{"message":{"role":"assistant","content":result.to_string()}}]});
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
        vec![serde_json::to_vec(&reply).unwrap()], End::Finish)]).await;
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let response = serde_json::to_value(prepared.execute(&Cancellation::new(), None).await).unwrap();
    let requests = server.requests();
    let [sent] = requests.as_slice() else { panic!("expected one image translation") };
    let body: Json = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["response_format"]["json_schema"]["schema"], serde_json::from_str::<Json>(options["schema"].as_str().unwrap()).unwrap());
    assert_eq!(response["result"], json!(result.to_string()));
}

#[test]
fn image_translation_refuses_a_schema_that_is_no_object_or_describes_no_png() {
    let fixture: Json = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/aux-request.json")).unwrap();
    let case = fixture["cases"].as_array().unwrap().iter().find(|row| row["id"] == "image-translation-auto").unwrap();
    let (_directory, mut store, intent) = stored(&database(&records(&fixture["defaults"])));
    let options = case["options"].clone();
    let mut dynamic = options.clone();
    dynamic["schema"] = json!("interface Region {\n    {{char}}: string;\n}");
    let request = page_request("dynamic-schema", intent.target.expected_revision, "translate", &case["messages"], &dynamic);
    let refusal = request.capture(&mut store, AGENT).unwrap().err().expect("dynamic caller schema");
    assert_eq!(serde_json::to_value(refusal).unwrap(), json!({"unsupported":"jsonSchema"}));
    for url in ["assets/default.png", "https://synthetic.invalid/image.png", "data:image/png;base64,"] {
        let mut messages = case["messages"].clone();
        messages[0]["multimodals"][0]["base64"] = json!(url);
        let request = page_request("invalid-image", intent.target.expected_revision, "translate", &messages, &options);
        let refusal = request.capture(&mut store, AGENT).unwrap().err().expect("invalid image");
        assert_eq!(serde_json::to_value(refusal).unwrap(), json!({"unsupported":"multimodals"}), "{url}");
    }
    let mut messages = case["messages"].clone();
    let image = json!({"type":"image","base64":"data:image/png;base64,AAAA"});
    messages[0]["multimodals"] = json!([image, image]);
    let request = page_request("large-image", intent.target.expected_revision, "translate", &messages, &json!({"noMultiGen":true}));
    for (max_json_bytes, refusal) in [(56, None), (48, Some(json!({"unsupported":"limit:json-bytes"})))] {
        let limits = risunest_ir::Limits { max_json_bytes, ..super::PREPARATION_LIMITS };
        let budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(request.screen_media(&budget).err().map(|error| json!(super::Response::refused(error))), refusal, "{max_json_bytes}");
    }
}

#[test]
fn a_request_goes_out_for_a_character_or_chat_that_is_not_saved_yet() {
    let mut db = database(&records(&json!({"subModel":"gpt4om","openAIKey":"synthetic"})));
    // A request trigger needs the conversation, if there is one.
    db["characters"][0]["triggerscript"] = json!([{"comment":"","type":"request","conditions":[],
        "effect":[{"type":"triggerlua","code":"listenEdit('editRequest', function(id, value) return value end)"}]}]);
    let (_directory, mut store, intent) = stored(&db);
    let mut ask = |character: Option<&str>, chat: Option<&str>| {
        let mut request = page_request("not-saved", intent.target.expected_revision, "submodel", &json!([{"role":"user","content":"Hi"}]), &json!({}));
        if let Some(id) = character { request.character_id = Some(id.into()); }
        if let Some(id) = chat { request.conversation_id = Some(id.into()); }
        request.capture(&mut store, AGENT).unwrap().is_ok()
    };
    assert_eq!([ask(None, None), ask(None, Some("new chat")), ask(Some("new character"), None)], [true; 3]);
}

#[test]
fn a_content_that_is_not_text_reaches_only_a_request_of_a_plugin() {
    let (_directory, mut store, intent) = stored(&database(&records(&json!({"aiModel":"gpt4o","subModel":"gpt4om","openAIKey":"synthetic"}))));
    for content in [json!([{"type":"text","text":"Hi"}]), Json::Null] {
        let messages = json!([{"role":"user","content":content}]);
        let mut ask = |options: Json| page_request("content", intent.target.expected_revision, "submodel", &messages, &options).capture(&mut store, AGENT).unwrap();
        assert!(ask(json!({"direct":true,"staticModel":"gpt4o","blockPlugins":true})).is_ok(), "{content}");
        let refusal = ask(json!({})).err().expect("an unescaped content");
        assert_eq!(json!(refusal), json!({"type":"fail","result":"Message content must be text","thrown":true}), "{content}");
    }
}

#[tokio::test]
async fn a_page_stream_shows_its_text_before_the_provider_ends() {
    let settings = json!({"subModel":"gpt4om","openAIKey":"synthetic","useStreaming":true});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let frame = json!({"choices":[{"index":0,"delta":{"content":"Low tide"}}]});
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "text/event-stream")],
        vec![format!("data: {frame}\n\n").into_bytes()], End::Hold)]).await;
    let mut request = page_request("page-stream", intent.target.expected_revision, "submodel",
        &json!([{"role":"user","content":"Hi"}]), &json!({"useStreaming":true,"acceptStream":true}));
    let (sender, mut shown) = tokio::sync::mpsc::unbounded_channel();
    request.progress = Some(Arc::new(move |text| { let _ = sender.send(text); }));
    let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("page stream");
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let cancel = Cancellation::new();
    let pending = prepared.execute(&cancel, None);
    tokio::pin!(pending);
    let first = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            reply = &mut pending => panic!("settled before the provider ended: {}", json!(reply)),
            text = shown.recv() => text,
        }
    }).await.expect("no text while the provider was sending");
    assert_eq!(first.as_deref(), Some("Low tide"));
    cancel.cancel();
    assert_eq!(json!(pending.await), json!({"type":"fail","result":"Aborted"}));
}

#[tokio::test]
async fn a_request_that_ran_a_tool_is_not_sent_again() {
    let chat = |message: Json| json!({"choices":[{"message":message}]});
    let claude = |content: Json| json!({"type":"message","role":"assistant","content":content,"stop_reason":"tool_use"});
    let failure = json!({"error":{"message":"Synthetic failure"}});
    for (model, first, follow_up, kind) in [
        // A blank reply would move on to the fallback model, and a failed one would first be tried again.
        ("gpt4om", chat(json!({"role":"assistant","content":"","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]})), (200, chat(json!({"role":"assistant","content":""}))), "success"),
        ("claude-sonnet-4-6", claude(json!([{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}])), (400, failure), "fail"),
    ] {
        let settings = json!({"subModel":"gpt4om","openAIKey":"synthetic","claudeAPIKey":"synthetic","requestRetrys":1,
            "fallbackWhenBlankResponse":true,"fallbackModels":{"model":[],"memory":[],"emotion":[],"translate":[],"otherAx":[model,"gpt4o"]}});
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let server = serve(|_, _| {
            // The spare reply is for a family that tries its own follow-up again.
            let replies = [(200, first.clone()), follow_up.clone(), follow_up.clone()];
            replies.into_iter().map(|(status, body)| respond(&format!("{status} Fixture"), &[("Content-Type", "application/json")],
                vec![body.to_string().into_bytes()], End::Finish)).collect()
        }).await;
        let request = page_request("tool-once", intent.target.expected_revision, "otherAx", &json!([{"role":"user","content":"Hi"}]),
            &json!({"noMultiGen":true,"risuAccess":true}));
        assert!(request.needs_host());
        let port = HostPort::default().with_mcp();
        let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("tool request");
        for target in &mut prepared.plan.targets {
            let super::Attempt::Compatible(provider) = &mut target.attempt else { panic!("{model}: provider") };
            point(provider, &server.origin);
        }
        let port = Arc::new(port);
        let case = json!({"id":"tool-once","risuAccess":true,"tools":[{"name":"lookup","description":"","inputSchema":{"type":"object"}}],
            "toolCalls":[{"name":"lookup","arguments":{},"result":[{"type":"text","text":"done"}]}]});
        let cancel = Cancellation::new();
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(prepared.execute(&cancel, Some(port.clone())), replay_plugins(&port, &case, "otherAx"))
        }).await.unwrap_or_else(|_| panic!("{model}: the tool was offered again"));
        assert_eq!(json!(reply)["type"], kind, "{model}");
        let offers: Vec<Json> = server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect();
        assert_eq!(offers.iter().filter(|body| body["messages"].as_array().unwrap().len() == 1).count(), 1, "{model}: {offers:?}");
    }
}

fn tool_settings(patch: Json) -> Json {
    let mut settings = json!({"subModel":"gpt4om","openAIKey":"synthetic","enabledModules":["dice","graph"],"modules":[
        {"id":"dice","mcp":{"url":"internal:dice"}},{"id":"graph","mcp":{"url":"internal:graphmem"}},{"id":"other","mcp":{"url":"plugin:other"}}]});
    settings.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
    settings
}

/// A model that writes to the memory graph, if the request offers that, and then answers.
async fn tool_server(offered: bool) -> crate::native_generation::ollama_transport_tests::generation::loopback::Server {
    let write = json!({"role":"assistant","content":"Writing.","tool_calls":[{"id":"call_1","type":"function",
        "function":{"name":"writeMemory","arguments":"{\"name\":\"tide\",\"summary\":\"low\"}"}}]});
    let messages = offered.then_some(write).into_iter().chain([json!({"role":"assistant","content":"Done."})]);
    serve(|_, _| messages.map(|message| respond("200 OK", &[("Content-Type", "application/json")],
        vec![json!({"choices":[{"message":message}]}).to_string().into_bytes()], End::Finish)).collect()).await
}

/// The page of a request, which holds the memory graph. Returns the tools it ran.
async fn graph_page<T>(port: &HostPort, pending: impl std::future::Future<Output = T>) -> (T, Vec<Json>) {
    let (consumer, mut ran) = (uuid::Uuid::new_v4(), Vec::new());
    tokio::pin!(pending);
    loop {
        let next = tokio::select! { biased;
            reply = &mut pending => return (reply, ran),
            next = port.exchange(consumer, true, None, None, Duration::from_secs(20)) => next.unwrap(),
        };
        let HostExchange::Call { id, .. } = next else { continue };
        let call = &serde_json::to_value(next).unwrap()["call"];
        assert_eq!((&call["kind"], &call["entry"]), (&json!("mcp"), &json!("internal:graphmem")), "{call}");
        let value = match call["action"].as_str().unwrap() {
            "initialize" => json!(true),
            "list" => json!([{"name":"writeMemory","description":"","inputSchema":{"type":"object"}}]),
            _ => {
                ran.push(json!([call["name"], call["arguments"]]));
                json!([{"type":"text","text":"Saved."}])
            }
        };
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":value}).to_string()})).unwrap();
        port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    }
}

fn assert_tool_round(server: &crate::native_generation::ollama_transport_tests::generation::loopback::Server, ran: Vec<Json>, offered: bool, id: &str) {
    let bodies: Vec<Json> = server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect();
    let names = |body: &Json| body.get("tools").map(|tools| tools.as_array().unwrap().iter().map(|tool| tool["function"]["name"].clone()).collect::<Vec<_>>());
    if !offered {
        assert_eq!((bodies.len(), names(&bodies[0]), ran), (1, None, vec![]), "{id}");
        return;
    }
    let tools = Some(vec![json!("rollDice"), json!("writeMemory")]);
    assert_eq!(bodies.iter().map(names).collect::<Vec<_>>(), [tools.clone(), tools], "{id}");
    assert_eq!(ran, [json!(["writeMemory", {"name":"tide","summary":"low"}])], "{id}");
    assert_eq!(bodies[1]["messages"].as_array().unwrap().last().unwrap()["content"], "Saved.", "{id}");
}

#[tokio::test]
async fn module_tools_go_with_the_requests_of_a_send_whose_switch_is_on() {
    type Resolve = fn(&PreparationSnapshot, &Json) -> Result<AuxPlan, PreparationError>;
    let groups: [(&str, bool, &str, Resolve); 3] = [
        ("risunestMcpScript", true, "submodel", |snapshot, db| super::resolve_script("submodel", Overrides::default(), snapshot, db, None, AGENT)),
        ("risunestMcpMemory", false, "memory", |snapshot, db| super::resolve_summary(snapshot, db, AGENT)),
        ("risunestMcpEmotion", false, "emotion", |snapshot, db| resolve("emotion", Overrides::default(), snapshot, db, None, AGENT)),
    ];
    for (key, default, mode, resolve) in groups {
        for stored in [None, Some(true), Some(false)] {
            let (id, offered) = (format!("{key} {stored:?}"), stored.unwrap_or(default));
            // The other switches do not matter.
            let mut patch = json!({"risunestMcpChat":!offered,"risunestMcpScript":!offered,"risunestMcpMemory":!offered,"risunestMcpEmotion":!offered});
            match stored { Some(on) => patch[key] = json!(on), None => { patch.as_object_mut().unwrap().remove(key); } }
            let (_directory, snapshot) = snapshot(&tool_settings(patch));
            let mut plan = resolve(&snapshot, &effective_settings(&snapshot).unwrap()).unwrap();
            assert_eq!(plan.needs_plugin_port(), offered, "{id}");
            let server = tool_server(offered).await;
            point(plan.provider_mut().unwrap(), &server.origin);
            let (budget, port, cancel) = (budget(), Arc::new(HostPort::default().with_mcp().preparing()), Cancellation::new());
            let user = Text::from_str("Synthetic user", &budget).unwrap();
            let request = SubRequest { mode: Text::from_str(mode, &budget).unwrap(), options: Value::Undefined, collect_plugin_stream: false,
                messages: vec![PromptMessage::new(Role::User, Text::from_str("Hi", &budget).unwrap())] };
            let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None,
                plugin_port: Some(port.clone()), hypa_v3: false };
            let (reply, ran) = graph_page(&port, run(&mut plan, &request, context, &cancel)).await;
            let HostReply::Llm(Ok(_)) = reply.unwrap() else { panic!("{id}: no answer") };
            assert_tool_round(&server, ran, offered, &id);
        }
    }
}

#[tokio::test]
async fn module_tools_go_with_a_page_request_that_asks_for_them() {
    for offered in [false, true] {
        // The page has read the switch.
        let (_directory, mut store, intent) = stored(&database(&records(&tool_settings(json!({"risunestMcpScript":false})))));
        let options = if offered { json!({"mcpTools":true}) } else { json!({}) };
        let request = page_request("module-tools", intent.target.expected_revision, "translate", &json!([{"role":"user","content":"Hi"}]), &options);
        assert_eq!(request.needs_host(), offered);
        let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("request with tools");
        let server = tool_server(offered).await;
        point(prepared.plan.provider_mut().unwrap(), &server.origin);
        let (port, cancel) = (Arc::new(HostPort::default().with_mcp()), Cancellation::new());
        let (reply, ran) = graph_page(&port, prepared.execute(&cancel, Some(port.clone()))).await;
        let text = if offered { "Writing.\n\n\n\nDone." } else { "Done." };
        assert_eq!((&json!(reply)["type"], &json!(reply)["result"]), (&json!("success"), &json!(text)));
        assert_tool_round(&server, ran, offered, &format!("offered: {offered}"));
    }
}

#[tokio::test]
async fn a_page_request_ends_as_a_throw_when_a_server_of_the_modules_does_not_start() {
    let (_directory, mut store, intent) = stored(&database(&records(&tool_settings(json!({})))));
    let request = page_request("module-tools", intent.target.expected_revision, "translate", &json!([{"role":"user","content":"Hi"}]), &json!({"mcpTools":true}));
    let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("request with tools");
    let server = tool_server(false).await;
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let (port, cancel, consumer) = (Arc::new(HostPort::default().with_mcp()), Cancellation::new(), uuid::Uuid::new_v4());
    let answer = async {
        let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { panic!("expected a start: {call:?}") };
        assert_eq!(json!(call)["call"]["action"], "initialize");
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":false,"message":"Error: Synthetic failure"}"#})).unwrap();
        port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(prepared.execute(&cancel, Some(port.clone())), answer)
    }).await.expect("the request did not settle");
    assert_eq!(json!(reply), json!({"type":"fail","thrown":true,"result":"Synthetic failure"}));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_stopped_request_does_not_wait_for_a_server_that_never_answers() {
    let json_reply = |body: Json| respond("200 OK", &[("Content-Type", "application/json")], vec![body.to_string().into_bytes()], End::Finish);
    let rpc = |result: Json| json_reply(json!({"jsonrpc":"2.0","result":result}));
    let call = json!({"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]});
    let server = serve(|_, _| vec![
        rpc(json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"Synthetic","version":"1"}})), rpc(Json::Null),
        rpc(json!({"tools":[{"name":"lookup","description":"","inputSchema":{"type":"object"}}]})),
        json_reply(json!({"choices":[{"message":call}]})), Reply::HoldHeaders,
    ]).await;
    let modules = json!({"enabledModules":["remote"],"modules":[{"id":"remote","mcp":{"url":format!("{}/mcp", server.origin)}}]});
    let (_directory, mut store, intent) = stored(&database(&records(&tool_settings(modules))));
    let request = page_request("silent-server", intent.target.expected_revision, "translate", &json!([{"role":"user","content":"Hi"}]), &json!({"mcpTools":true}));
    let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("request with tools");
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let (port, cancel) = (Arc::new(HostPort::default().with_mcp()), Cancellation::new());
    let stop = async {
        while server.requests().len() < 5 { server.seen().await; }
        cancel.cancel();
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(prepared.execute(&cancel, Some(port.clone())), stop)
    }).await.expect("the request waits for the server");
    assert_eq!(json!(reply)["result"], "Aborted");
    assert_eq!(server.requests().len(), 5, "nothing is sent after the Stop");
}

#[tokio::test]
async fn web_requests_reject_a_non_text_replacement_instead_of_using_it_as_an_image_prompt() {
    let fixture: Json = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/aux-request.json")).unwrap();
    let case = fixture["cases"].as_array().unwrap().iter().find(|row| row["id"] == "image-prompt").unwrap();
    let mut settings = fixture["defaults"].clone();
    settings.as_object_mut().unwrap().extend(case["settings"].as_object().unwrap().clone());
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let mut request = page_request("invalid-prompt", intent.target.expected_revision, "submodel", &case["messages"], &case["options"]);
    request.options.has_current_char = true;
    request.host.plugins = Some(PluginCapture { settled: true, replacer_after_request: 1, ..Default::default() });
    let registration = super::Registration::start("invalid-prompt", request.needs_host()).unwrap();
    let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("image-prompt admission");
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
        vec![serde_json::to_vec(&case["replies"][0]["body"]).unwrap()], End::Finish)]).await;
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let port = registration.plugin_port.as_ref().unwrap();
    let answer = async {
        let consumer = uuid::Uuid::new_v4();
        let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { panic!("expected an after-request hook: {call:?}") };
        assert_eq!(json!(call)["call"]["kind"], "replacerAfterRequest");
        let reply = json!({"ok":false,"fallbackText":"false"});
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
        port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(prepared.execute(&registration.cancel, Some(port.clone())), answer)
    }).await.expect("image request did not settle");
    assert_eq!(json!(result), json!({"type":"fail","thrown":true,"result":"Invalid plugin response"}));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn system_only_format_throw_stops_aux_before_dispatch_or_fallback() {
    for model in ["mistral-small-latest", "xcustom:::first", "echo_model", "custom", "pluginmodel:::synthetic"] {
        let server = serve(|_, _| vec![Reply::Close]).await;
        let url = format!("{}/v1/chat/completions", server.origin);
        // The fallback accepts a full system prompt, even when the preset overrides stock model flags.
        let settings = settings(&fixture("mistral"), &json!({
            "subModel":model, "fallbackModels":{"submodel":["","xcustom:::fallback"]}, "requestRetrys":0,
            "enableCustomFlags":matches!(model, "echo_model" | "custom"), "customFlags":[7],
            "echoMessage":"Synthetic reply", "echoDelay":0, "currentPluginProvider":"missing",
            "customModels":[
                {"id":"xcustom:::first","internalId":"first","format":0,"url":url,"flags":[7],"key":"","params":""},
                {"id":"xcustom:::fallback","internalId":"fallback","format":0,"url":url,"flags":[6],"key":"","params":""}
            ]
        }));
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let mut request = page_request("system-only", intent.target.expected_revision, "submodel",
            &json!([{"role":"system","content":"Summarize the tide."}]), &json!({"useStreaming":false}));
        request.host.plugins = match model {
            "custom" => Some(plugin_capture("missing")),
            "pluginmodel:::synthetic" => {
                let mut capture = plugin_capture("provider");
                capture.replacer_before_request = 0;
                capture.replacer_after_request = 0;
                capture.aux_providers[0].model.as_mut().unwrap()["flags"] = json!([7]);
                Some(capture)
            }
            _ => None,
        };
        let registration = super::Registration::start("system-only", request.needs_host()).unwrap();
        let mut prepared = request.capture(&mut store, AGENT).unwrap()
            .unwrap_or_else(|refusal| panic!("{model}: {}", json!(refusal)));
        if model == "mistral-small-latest" { point(prepared.plan.provider_mut().unwrap(), &server.origin); }
        let pending = prepared.execute(&registration.cancel, registration.plugin_port.clone());
        let response = if let Some(port) = &registration.plugin_port {
            tokio::select! {
                result = pending => result,
                call = port.exchange(uuid::Uuid::new_v4(), true, None, None, Duration::from_secs(20)) =>
                    panic!("system-only AUX {model} reached the plugin host: {call:?}"),
            }
        } else { pending.await };
        assert!(server.requests().is_empty(), "system-only AUX {model} sent a request");
        let result = json!(response);
        assert!(result["type"] == "fail" && result["thrown"] == true && result["result"].as_str().is_some_and(|s| s.contains("role")),
            "system-only AUX {model} did not throw a role error: {result}");
    }
}

#[tokio::test]
async fn a_plugin_failure_that_refuses_a_retry_is_returned_from_the_first_call() {
    let settings = json!({"subModel":"pluginmodel:::synthetic","requestRetrys":1});
    for no_retry in [true, false] {
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let mut request = page_request("refused", intent.target.expected_revision, "submodel",
            &json!([{"role":"user","content":"Hi"}]), &json!({}));
        let mut capture = plugin_capture("provider");
        capture.replacer_before_request = 0;
        capture.replacer_after_request = 0;
        request.host.plugins = Some(capture);
        let registration = super::Registration::start("refused", request.needs_host()).unwrap();
        let prepared = request.capture(&mut store, AGENT).unwrap().ok().unwrap();
        let port = registration.plugin_port.as_ref().unwrap();
        let answers = async {
            let consumer = uuid::Uuid::new_v4();
            for _ in 0..if no_retry { 1 } else { 2 } {
                let next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
                let HostExchange::Call { id, .. } = next else { panic!("expected a provider call, got {next:?}") };
                let mut value = json!({"kind":"fail","value":"invalid request"});
                if no_retry { value["noRetry"] = json!(true); }
                let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":value}).to_string()})).unwrap();
                port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
            }
            // Another call would wait here for an answer.
            let next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await;
            panic!("the provider was called again: {next:?}");
        };
        let result = tokio::select! { biased;
            result = prepared.execute(&registration.cancel, Some(port.clone())) => json!(result),
            () = answers => unreachable!(),
        };
        let mut expected = json!({"type":"fail","result":"invalid request","model":"pluginmodel:::synthetic"});
        if no_retry { expected["noRetry"] = json!(true); }
        assert_eq!(result, expected);
    }
}

#[tokio::test]
async fn web_requests_block_plugin_models_without_offering_the_call() {
    let settings = json!({"subModel":"pluginmodel:::synthetic","requestRetrys":0});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let mut request = page_request("blocked", intent.target.expected_revision, "submodel",
        &json!([{"role":"user","content":"Hi"}]), &json!({"blockPlugins":true}));
    let mut capture = plugin_capture("provider");
    capture.replacer_before_request = 0;
    capture.replacer_after_request = 0;
    request.host.plugins = Some(capture);
    let registration = super::Registration::start("blocked", request.needs_host()).unwrap();
    let prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("blocked model must return a caller-visible failure");
    let port = registration.plugin_port.as_ref().unwrap();
    let result = tokio::select! {
        result = prepared.execute(&registration.cancel, Some(port.clone())) => result,
        call = port.exchange(uuid::Uuid::new_v4(), true, None, None, Duration::from_secs(20)) =>
            panic!("blocked request did not finish before dispatch: {call:?}"),
    };
    assert_eq!(json!(result), json!({"type":"fail","result":"Plugin calls are blocked by the caller."}));
}

#[test]
fn web_requests_refuse_unserved_options_and_only_selected_request_hooks() {
    let lua = json!({"type":"start","effect":[{"type":"triggerlua","code":"listenEdit('editRequest', function(id, data) return data end)"}]});
    let request = json!({"comment":"","type":"request","conditions":[],"effect":[
        {"type":"v2SplitString","source":"{{axmodel}}","sourceType":"value","delimiter":"/,/","delimiterType":"regex",
            "outputVar":"parts","indent":0}
    ]});
    let cases = [
        ("dynamic extraction", json!({"jsonSchemaEnabled":true,"jsonSchema":"{}","extractJson":"{{char}}"}),
            json!({}), json!({}), json!({}), ""),
        ("custom flags", json!({"enableCustomFlags":true}), json!({}), json!({}), json!({}), ""),
        ("V3 flags", json!({"subModel":"pluginmodel:::synthetic","enableCustomFlags":true,"customFlags":[]}),
            json!({}), json!(plugin_capture("provider")), json!({}), ""),
        ("page model", json!({"subModel":"hf:::synthetic/page-model"}), json!({}), json!({}), json!({}), ""),
        ("NovelList", json!({"subModel":"novellist"}), json!({}), json!({}), json!({}), ""),
        ("before", json!({}), json!({}), json!({"replacerBeforeRequest":1}), json!({}), ""),
        ("after", json!({}), json!({}), json!({"replacerAfterRequest":1}), json!({}), ""),
        ("interceptor", json!({}), json!({}), json!({"bodyIntercepters":1}), json!({}), ""),
        ("starting", json!({}), json!({}), json!({"settled":false,"replacerBeforeRequest":1}), json!({}), "plugins"),
        ("plugin MCP", json!({}), json!({}), json!({"mcpIds":["plugin:aux"]}), json!({}), ""),
        ("newer direct model", json!({"subModel":"hf:::synthetic/page-model"}), json!({"direct":true,"expectedModel":"gpt4o"}),
            json!({}), json!({}), ""),
        ("direct custom", json!({}), json!({"direct":true,"staticModel":"custom","blockPlugins":true}), json!({}), json!({}), ""),
        ("direct Ollama formatting", json!({"enableCustomFlags":true,"customFlags":[]}),
            json!({"direct":true,"staticModel":"ollama-hosted"}), json!({}), json!({}), ""),
        ("direct interceptor", json!({}), json!({"direct":true,"expectedModel":"gpt4o"}), json!({"bodyIntercepters":1}), json!({}), ""),
        ("direct skips outer hooks", json!({}), json!({"direct":true,"expectedModel":"gpt4o"}),
            json!({"mcpIds":["plugin:aux"],"replacerBeforeRequest":1,"replacerAfterRequest":1}), json!({"triggerscript":[request,lua]}), ""),
        ("card trigger", json!({}), json!({}), json!({}), json!({"triggerscript":[request]}), ""),
        ("card Lua", json!({}), json!({}), json!({}), json!({"triggerscript":[lua]}), ""),
        ("module MCP", json!({"modules":[{"id":"m","mcp":{"url":"internal:dice"}}],"enabledModules":["m"]}),
            json!({}), json!({}), json!({}), ""),
        ("module Lua", json!({"modules":[{"id":"m","trigger":[lua]}]}), json!({}), json!({}), json!({"modules":["m"]}), ""),
        ("module trigger", json!({"modules":[{"id":"m","trigger":[request]}],"moduleIntergration":"m"}),
            json!({}), json!({}), json!({}), ""),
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

#[test]
fn page_schema_renders_without_an_open_conversation_even_in_plugin_memory_mode() {
    let settings = json!({"subModel":"gpt4om","openAIKey":"synthetic","jsonSchemaEnabled":true,
        "jsonSchema":"interface Summary {\n    a{{getvar::mood}}: string;\n}"});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    for (mode, options) in [
        ("submodel", json!({"hasCurrentChar":true,"noMultiGen":true})),
        ("memory", json!({"direct":true,"expectedModel":"gpt4om","genTime":1,"blockPlugins":true})),
    ] {
        let mut request = page_request(mode, intent.target.expected_revision, mode, &json!([{"role":"user","content":"Hi"}]), &options);
        request.conversation_id = None;
        request.host.plugins = Some(PluginCapture { settled: true, ..Default::default() });
        let refusal = request.capture(&mut store, AGENT).unwrap().err();
        assert_eq!(json!(refusal), Json::Null, "{mode}");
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
                let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: false };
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
fn auxiliary_openrouter_instruct_preview_uses_the_submodel_template() {
    let fixture = fixture("openai");
    let mut plan = plan(&settings(&fixture, &json!({"subModel":"openrouter","openrouterRequestModel":"openai/gpt-4o-mini",
        "openrouterKey":"synthetic-router-key","useInstructPrompt":true,"instructChatTemplate":"jinja",
        "JinjaTemplate":"{{ risu_user }}|{{ risu_char }}|{{ messages[0].content }}"})), None).unwrap();
    let Some(CompatibleProvider::OpenAiCompatible(config)) = plan.provider_mut() else { panic!("expected OpenRouter") };
    let budget = budget();
    let preview = crate::native_generation::openai_transport::preview(request(&fixture, &budget).messages, config, &budget).unwrap();
    let request: Json = serde_json::from_str(&text(&preview)).unwrap();
    let body = &request["body"];
    assert_eq!(body["model"], "openai/gpt-4o-mini");
    assert_eq!(body["prompt"], format!("Synthetic user|Synthetic character|{}", fixture["messages"][0]["content"].as_str().unwrap()),
        "OpenRouter auxiliary prompt");
    assert!(body.get("messages").is_none());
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

#[test]
fn plugin_primary_summaries_use_the_selected_cloud_format() {
    for (format, path) in [(0, "chat/completions"), (18, "responses")] {
        let settings = json!({"aiModel":"pluginmodel:::synthetic", "subModel":"ollama-cloud", "ollamaRequestFormat":format,
            "ollamaCloudModel":"synthetic-cloud", "ollamaApiKey":"synthetic", "enableCustomFlags":true, "customFlags":[],
            "systemRoleReplacement":"user", "systemContentReplacement":"Note: {{slot}}"});
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let mut request = page_request("cloud-format", intent.target.expected_revision, "memory",
            &json!([{"role":"system","content":"Brief"}, {"role":"user","content":"Summarize."}]), &json!({}));
        request.host.plugins = Some(PluginCapture { settled: true, provider: plugin_capture("provider").aux_providers.pop(), ..Default::default() });
        let mut prepared = request.capture(&mut store, AGENT).unwrap()
            .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
        let Some(CompatibleProvider::OpenAiCompatible(config)) = prepared.plan.provider_mut() else { panic!("expected Cloud format {format}") };
        let preview = crate::native_generation::openai_transport::preview(prepared.request.messages, config, &prepared.budget).unwrap();
        let wire: Json = serde_json::from_str(&text(&preview)).unwrap();
        assert_eq!(wire["url"], format!("https://ollama.com/v1/{path}"));
        assert_eq!(wire["body"]["model"], "synthetic-cloud");
        let first = &wire["body"][if format == 18 { "input" } else { "messages" }][0];
        assert_eq!(first["role"], "user");
        let content = if format == 18 { &first["content"][0]["text"] } else { &first["content"] };
        assert_eq!(content, "Note: Brief");
    }
}

#[test]
fn memory_summary_plans_resolve_to_native_requests_and_defer_only_a_schema_they_read() {
    let (openai, anthropic) = (fixture("openai"), fixture("anthropic"));
    // Only a request that reads the schema waits for the conversation to render it.
    let schema = "interface Summary {\n    answer: string; // {{char}}\n}";
    for (label, fixture, patch, defers) in [
        ("fallback schema", &openai, json!({"fallbackModels":{"memory":["gpt-5.4-pro","gpt4om"]},"jsonSchemaEnabled":true,"jsonSchema":schema}), true),
        ("Gemini schema", &openai, json!({"subModel":"gemini-2.5-flash","jsonSchemaEnabled":true,"jsonSchema":schema}), true),
        ("Claude key", &anthropic, json!({"jsonSchemaEnabled":true,"jsonSchema":"answer","extractJson":"{{char}}"}), true),
        ("Claude ignores the schema", &anthropic, json!({"jsonSchemaEnabled":true,"jsonSchema":"{{char}}","extractJson":"answer"}), false),
        ("disabled schema", &openai, json!({"jsonSchemaEnabled":false,"jsonSchema":schema}), false),
        ("JSON schema", &openai, json!({"jsonSchemaEnabled":true,"jsonSchema":r#"{"description":"{{char}}"}"#}), false),
        ("Claude without a key", &anthropic, json!({"jsonSchemaEnabled":true,"jsonSchema":schema}), false),
    ] {
        assert_eq!(plan(&settings(fixture, &patch), None).unwrap().defers_schema(), defers, "{label}");
    }
    // TypeScript clears the old `cipherChat` setting before it sends.
    for (fixture, patch) in [(&openai, json!({})), (&openai, json!({"cipherChat":true})), (&anthropic, json!({}))] {
        assert!(plan(&settings(fixture, &patch), None).unwrap().provider_mut().is_some(), "{patch}");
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
async fn direct_novellist_redacts_credentials_in_nested_failure_values() {
    let key = r#"synthetic-"key\echo"#;
    let body = json!({"error":"Invalid token","details":[{"key":key,"authorization":format!("Bearer {key}")}]});
    let server = serve(|_, _| vec![respond("401 Unauthorized", &[("Content-Type", "application/json")],
        vec![serde_json::to_vec(&body).unwrap()], End::Finish)]).await;
    let settings = json!({"novellistAPI":key});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let request = page_request("direct-novellist-redaction", intent.target.expected_revision, "model",
        &json!([{"role":"user","content":"Hello."}]), &json!({"direct":true,"staticModel":"novellist_damsel","blockPlugins":true}));
    let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("NovelList admission");
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let response = prepared.execute(&Cancellation::new(), None).await;
    assert_eq!(serde_json::to_value(response).unwrap(), json!({"type":"fail","result":{
        "error":"Invalid token","details":[{"key":"[redacted]","authorization":"[redacted]"}]
    }}));
}

#[tokio::test]
async fn direct_ollama_preserves_literal_text_and_reports_the_selected_model() {
    for custom in [false, true] {
        let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
            vec![br#"{"message":{"content":"Accepted"}}"#.to_vec()], End::Finish)]).await;
        let settings = json!({"ollamaURL":server.origin, "ollamaModel":"synthetic", "useStreaming":true, "jsonSchemaEnabled":true,
            "enableCustomFlags":custom, "customFlags":[], "systemRoleReplacement":"assistant", "systemContentReplacement":"Note: {{slot}}"});
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let messages = json!([{"role":"system","content":"literal role"},{"role":"user","content":"\u{e9b8}literal\u{e9b9}"}]);
        let request = page_request("direct-ollama", intent.target.expected_revision, "model", &messages,
            &json!({"direct":true,"staticModel":"ollama-hosted","blockPlugins":true}));
        let prepared = request.capture(&mut store, AGENT).unwrap().unwrap_or_else(|r| panic!("{}", serde_json::to_value(r).unwrap()));
        let response = prepared.execute(&Cancellation::new(), None).await;
        assert_eq!(serde_json::to_value(response).unwrap(), json!({"type":"success","result":"Accepted","model":"ollama-hosted"}));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let body: Json = serde_json::from_slice(&requests[0].body).unwrap();
        let expected = if custom { json!([{"role":"assistant","content":"Note: literal role"}, messages[1]]) } else { messages };
        assert_eq!(body["messages"], expected);
        assert_eq!(body["stream"], false);
    }
}

#[tokio::test]
async fn banned_echo_waits_for_stop_without_blocking_the_runtime() {
    let id = "banned-echo";
    let settings = json!({"subModel":"echo_model","echoMessage":"안녕","echoDelay":0,
        "banCharacterset":["NotAScript"],"requestRetrys":0});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    // The page's own list counts. An unknown script in it ends the request before it is sent.
    let messages = json!([{"role":"user","content":"Summarize."}]);
    let unknown = page_request("unknown-script", intent.target.expected_revision, "memory", &messages, &json!({"banCharacterset":["Hangul","NotAScript"]}));
    assert_eq!(unknown.capture(&mut store, AGENT).unwrap().err().map(|failure| json!(failure)), Some(json!({"type":"fail","thrown":true,
        "result":r"Invalid regular expression: /\p{Script=NotAScript}/gu: Invalid property name"})));
    let request = page_request(id, intent.target.expected_revision, "memory", &messages, &json!({"banCharacterset":["Hangul"]}));
    let registration = super::Registration::start(id, request.needs_host()).unwrap();
    let prepared = request.capture(&mut store, AGENT).unwrap()
        .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
    let pending = prepared.execute(&registration.cancel, registration.plugin_port.clone());
    tokio::pin!(pending);

    // A busy first poll also blocks Tokio's timers. Rescue a regression from outside the runtime.
    let (yielded, observed) = std::sync::mpsc::channel();
    let rescue = registration.cancel.clone();
    let watchdog = std::thread::spawn(move || {
        if observed.recv_timeout(Duration::from_secs(5)).is_err() { rescue.cancel(); }
    });
    let settled = tokio::select! { biased;
        _ = &mut pending => true,
        _ = std::future::ready(()) => false,
    };
    let _ = yielded.send(());
    watchdog.join().unwrap();
    assert!(!settled, "banned Echo settled before Stop");

    super::cancel(id.into());
    let response = tokio::time::timeout(Duration::from_secs(5), pending).await.expect("Stop must end banned Echo");
    assert_eq!(serde_json::to_value(response).unwrap(), json!({"type":"fail","result":"Aborted"}));
}

#[tokio::test(start_paused = true)]
async fn preparation_echo_rechecks_live_bans() {
    use super::{run_preparation, BannedScripts};
    use tokio::time::timeout;
    for stop in [false, true] {
        let mut plan = plan(&json!({"subModel":"echo_model","echoMessage":"안녕","echoDelay":4,"banCharacterset":[]}), None).unwrap();
        let budget = budget();
        let user = Text::from_str("Synthetic user", &budget).unwrap();
        let request = request(&fixture("openai"), &budget);
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: false };
        let cancel = Cancellation::new();
        let (changes, updates) = tokio::sync::watch::channel(None);
        let pending = run_preparation(&mut plan, &request, context, &cancel, Some(updates), None);
        tokio::pin!(pending);

        // Change the setting during Echo's delay. Once its timer has fired, removal must not start another timer.
        assert!(timeout(Duration::from_secs(1), &mut pending).await.is_err());
        changes.send(Some(Arc::new(BannedScripts::from_names(&["Hangul".into()]).unwrap()))).unwrap();
        assert!(timeout(Duration::from_secs(5), &mut pending).await.is_err(), "banned Echo must wait for an edit or cancellation");
        if stop { cancel.cancel(); } else { changes.send(Some(Arc::new(BannedScripts::default()))).unwrap(); }
        let result = timeout(Duration::from_secs(1), pending).await.expect("Echo must settle without repeating its delay");
        if stop {
            assert!(matches!(result, Ok(HostReply::Llm(Err(failure))) if failure.category == FailureCategory::Cancelled));
        } else {
            let Ok(HostReply::Llm(Ok(output))) = result else { panic!("removing the ban must release Echo") };
            assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), ["안녕"]);
        }
    }
}

#[tokio::test]
async fn mancer_retries_an_unreadable_reply_then_uses_the_echo_fallback() {
    for fallback in [true, false] {
        let server = serve(|_, _| (0..2).map(|_| respond("200 OK", &[("Content-Type", "application/json")],
            vec![br#"{"results":[]}"#.to_vec()], End::Finish)).collect()).await;
        let models = if fallback { json!(["mancer","echo_model"]) } else { json!(["mancer"]) };
        let settings = json!({
            "fallbackModels":{"memory":models}, "requestRetrys":1, "useStreaming":true,
            "textgenWebUIBlockingURL":format!("{}/api", server.origin), "mancerHeader":"synthetic-mancer",
            "instructChatTemplate":"jinja", "JinjaTemplate":"{{ strftime_now('%b %B') }}",
            "localStopStrings":["{{user}}:\\n","{{lastmessage}}","END"], "maxResponse":321, "temperature":80,
            "echoMessage":"Fallback summary.", "echoDelay":0
        });
        let (_directory, mut store, intent) = stored(&database(&records(&settings)));
        let mut request = page_request("mancer-summary", intent.target.expected_revision, "memory",
            &json!([{"role":"user","content":"Summarize the tide."}]),
            &json!({"useStreaming":false,"maxTokens":94,"temperature":0.26}));
        let months = |prefix: &str| (1..=12).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>();
        request.host = serde_json::from_value(json!({
            "timeZone":{"transitions":[[0,-3_600_000]],"end":1000}, "regexExcluded":false,
            "monthNames":{"short":months("short"),"long":months("long")}
        })).unwrap();
        let mut prepared = request.capture(&mut store, AGENT).unwrap()
            .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
        let super::Attempt::Compatible(CompatibleProvider::TextTemplate(config)) = &mut prepared.plan.targets[0].attempt else {
            panic!("expected Mancer");
        };
        config.clock = Box::new(risunest_ir::clock::Fixed(0.0));
        let response = serde_json::to_value(prepared.execute(&Cancellation::new(), None).await).unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "one Mancer retry");
        for request in requests {
            assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", "/api/v1/generate"));
            assert_eq!(request.header("x-api-key"), Some("synthetic-mancer"));
            let body: Json = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["prompt"], "short12 long12");
            assert_eq!(body["max_new_tokens"], 321);
            assert_eq!(body["truncation_length"], 94);
            assert_eq!(body["temperature"], 0.8);
            assert_eq!(body["stopping_strings"], json!(["Synthetic user:\n"," Second question. ","END"]));
        }
        if fallback {
            assert_eq!(response, json!({"type":"success","model":"echo_model","result":"Fallback summary."}), "Mancer fallback");
        } else {
            assert_eq!(response, json!({"type":"fail","result":"Error: error in request:Invalid Mancer response"}));
        }
    }
}

#[tokio::test]
async fn openrouter_free_summary_selects_the_catalog_model() {
    use crate::persistent_store::generation::preparation_tests::openrouter_catalog;
    let fixture = fixture("openai");
    let invalid = "{{ raise_exception('Invalid summary prompt') }}";
    for (available, template) in [(true, None), (false, None), (true, Some("Summary for {{ risu_user }} with {{ risu_char }}")), (true, Some(invalid))] {
        let (submodel, first) = if template.is_some() { ("gpt4o", "openrouter") } else { ("openrouter", "") };
        let catalog = if available { openrouter_catalog() } else { json!({"data":[]}) };
        let server = serve(|_, _| vec![
            respond("200 OK", &[("Content-Type", "application/json")], vec![serde_json::to_vec(&catalog).unwrap()], End::Finish),
            respond("200 OK", &[("Content-Type", "application/json")],
                vec![br#"{"choices":[{"index":0,"message":{"role":"assistant","content":"Synthetic summary."}}]}"#.to_vec()], End::Finish),
        ]).await;
        let mut plan = plan(&settings(&fixture, &json!({
            "subModel":submodel, "openrouterRequestModel":"risu/free", "openrouterKey":"synthetic-summary",
            "useInstructPrompt":template.is_some(), "instructChatTemplate":"jinja", "JinjaTemplate":template,
            "fallbackModels":{"memory":[first,"gpt4o"]}, "requestRetrys":0
        })), None).unwrap();
        plan.set_template_names("Renamed character", "Synthetic user");
        for (index, target) in plan.targets.iter_mut().enumerate() {
            let super::Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) = &mut target.attempt
                else { panic!("expected an OpenAI-compatible summary target") };
            let path = if index == 0 { "/api/v1/chat/completions" } else { "/v1/chat/completions" };
            config.set_direct_test_url(format!("{}{path}", server.origin));
        }
        let budget = budget();
        let user = Text::from_str("Synthetic user", &budget).unwrap();
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: false };
        let result = run(&mut plan, &request(&fixture, &budget), context, &Cancellation::new()).await;
        let requests = server.requests();
        let dispatched = available && template != Some(invalid);
        assert_eq!(requests.len(), if dispatched { 2 } else { 1 });
        assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("GET", "/api/v1/models"));
        assert!(requests[0].header("authorization") == Some("Bearer synthetic-summary"));
        if dispatched {
            assert_eq!((requests[1].method.as_str(), requests[1].path.as_str()), ("POST", "/api/v1/chat/completions"));
            assert_eq!(requests[1].header("authorization"), Some("Bearer synthetic-summary"));
            let body: Json = serde_json::from_slice(&requests[1].body).unwrap();
            assert_eq!(body["model"], "synthetic/first");
            assert_eq!(body["stream"], false);
            if template.is_some() {
                assert_eq!(body["prompt"], "Summary for Synthetic user with Renamed character");
                assert!(body.get("messages").is_none());
            }
            assert!(matches!(result, Ok(HostReply::Llm(Ok(output))) if text(&output.texts[0]) == "Synthetic summary."));
        } else if template == Some(invalid) {
            assert!(matches!(result, Ok(HostReply::Failed { message }) if text(&message) == "Invalid summary prompt"));
        } else {
            assert!(matches!(result, Ok(HostReply::Failed { .. })));
        }
    }
}

async fn intercept_cloud<T>(port: &HostPort, pending: impl std::future::Future<Output = T>, streamed: bool) -> T {
    let consumer = uuid::Uuid::new_v4();
    tokio::pin!(pending);
    let offer = tokio::select! {
        _ = &mut pending => panic!("Cloud {} settled before interception", if streamed { "script" } else { "summary" }),
        offer = port.exchange(consumer, true, None, None, Duration::from_secs(20)) => offer.unwrap(),
    };
    let HostExchange::Call { id, .. } = offer else { panic!("expected Cloud interceptor: {offer:?}") };
    let call = &json!(offer)["call"];
    assert_eq!(call["kind"], "bodyIntercepter");
    assert_eq!(call["label"], "ollama_sdk");
    let mut body: Json = serde_json::from_str(call["body"].as_str().expect("SDK JSON text")).unwrap();
    assert_eq!(body["stream"], streamed);
    body["options"]["temperature"] = json!(0.7);
    let reply = json!({"ok":true,"value":body.to_string()});
    let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
    port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    tokio::select! {
        result = &mut pending => result,
        extra = port.exchange(consumer, true, None, None, Duration::from_secs(30)) =>
            panic!("Cloud request did not settle after one interception: {extra:?}"),
    }
}

#[tokio::test]
async fn cloud_summary_masks_reflections_and_finishes_transport_failures_without_replay() {
    let key = "synthetic-cloud-summary-key";
    let server = serve(|_, _| vec![
        respond("200 OK", &[("Content-Type", "application/json")],
            vec![json!({"message":{"content":format!("Echo {key} synthetic-summary-override end")}}).to_string().into_bytes()], End::Finish),
        respond("403 Forbidden", &[("Content-Type", "application/json")],
            vec![json!({"error":format!("Rejected {key}")}).to_string().into_bytes()], End::Finish),
        Reply::Close,
    ]).await;
    let settings = json!({"aiModel":"pluginmodel:::fixture", "enableCustomFlags":true, "customFlags":[],
        "systemRoleReplacement":"assistant", "systemContentReplacement":"Note: {{slot}}",
        "subModel":"ollama-cloud","ollamaRequestFormat":15,"ollamaCloudModel":"synthetic-cloud",
        "ollamaApiKey":key,"ollamaURL":server.origin,"requestRetrys":0,
        "applyAdditionalParamsToAll":true,"additionalParams":[["header::X-Api-Key","synthetic-summary-override"]]});
    let (_directory, mut store, intent) = stored(&database(&records(&settings)));
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        let mut request = page_request("cloud-summary", intent.target.expected_revision, "memory",
            &json!([{"role":"system","content":"Brief"},{"role":"user","content":"Summarize the tide."}]), &json!({}));
        request.host.plugins = Some(PluginCapture { settled: true, body_intercepters: 1, ..Default::default() });
        let registration = super::Registration::start("cloud-summary", request.needs_host()).unwrap();
        let mut prepared = request.capture(&mut store, AGENT).unwrap()
            .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
        let super::Attempt::Ollama(target) = &mut prepared.plan.targets[0].attempt else { panic!("expected Cloud") };
        target.cloud.as_mut().unwrap().use_loopback(&server.origin, None);
        let port = registration.plugin_port.as_ref().unwrap();
        let result = intercept_cloud(port, prepared.execute(&registration.cancel, Some(port.clone())), false).await;
        outcomes.push(serde_json::to_value(result).unwrap());
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 3, "one request per call");
    for request in requests {
        assert_eq!(request.header("authorization"), Some("Bearer synthetic-cloud-summary-key"));
        assert_eq!(request.header("x-api-key"), Some("synthetic-summary-override"));
        let body: Json = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["messages"], json!([{"role":"assistant","content":"Note: Brief"}, {"role":"user","content":"Summarize the tide."}]));
        assert_eq!(body["options"]["temperature"], 0.7);
    }
    assert_eq!(outcomes, [
        json!({"type":"success","model":"ollama-cloud","result":"Echo [redacted] [redacted] end"}),
        json!({"type":"fail","result":"Rejected [redacted]","thrown":true}),
        json!({"type":"fail","result":"Failed to fetch","thrown":true}),
    ]);
}

#[tokio::test]
async fn ollama_memory_formats_the_request_with_the_active_preset_flags() {
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
        vec![br#"{"message":{"content":"summary"}}"#.to_vec()], End::Finish)]).await;
    let mut plan = plan(&json!({
        "aiModel":"pluginmodel:::fixture", "subModel":"ollama-hosted", "ollamaURL":server.origin, "ollamaModel":"synthetic",
        "enableCustomFlags":true, "customFlags":[7,9,10], "systemContentReplacement":"Note: {{slot}}",
        "systemRoleReplacement":"assistant"
    }), None).unwrap();
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: false };
    let messages = [(Role::System, "A"), (Role::Assistant, "B"), (Role::System, "C"), (Role::User, "D"), (Role::User, "E")]
        .into_iter().map(|(role, content)| PromptMessage::new(role, Text::from_str(content, &budget).unwrap())).collect();
    let request = SubRequest { mode: Text::from_str("memory", &budget).unwrap(), messages, options: Value::Undefined, collect_plugin_stream: false };
    let result = run(&mut plan, &request, context, &Cancellation::new()).await.unwrap();
    assert!(matches!(result, HostReply::Llm(Ok(_))), "{result:?}");
    let body: Json = serde_json::from_slice(&server.requests()[0].body).unwrap();
    assert_eq!(body["messages"], json!([
        {"role":"system","content":"A"}, {"role":"user","content":" "},
        {"role":"assistant","content":"B\nNote: C"}, {"role":"user","content":"D\nE"}
    ]));
}

#[tokio::test]
async fn every_provider_that_takes_files_sends_as_many_as_the_user_is_told() {
    let chat = json!({"choices":[{"message":{"role":"assistant","content":"Seen"}}]});
    for (model, reply) in [
        ("gpt4om", chat.clone()),
        ("gpt4o-response-api", json!({"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Seen"}]}]})),
        ("claude-sonnet-4-6", json!({"content":[{"type":"text","text":"Seen"}]})),
        ("gemini-3-flash-preview", json!({"candidates":[{"content":{"parts":[{"text":"Seen"}],"role":"model"},"finishReason":"STOP"}]})),
        ("mistral-small-latest", chat),
    ] { for script in [false, true] {
        let reply = serde_json::to_vec(&reply).unwrap();
        // A busy provider gets the same files again.
        let server = serve(move |_, _| {
            let json = [("Content-Type", "application/json")];
            let mut replies = Vec::from(["500 Internal Server Error", "503 Service Unavailable", "529 Overloaded"]
                .map(|status| respond(status, &json, vec![br#"{"error":{"message":"Synthetic overload"}}"#.to_vec()], End::Finish)));
            replies.push(respond("200 OK", &json, vec![reply.clone()], End::Finish));
            replies
        }).await;
        let mut plan = plan(&json!({"aiModel":"gpt4o","subModel":model,"requestRetrys":3,"antiServerOverloads":true,
            "openAIKey":"synthetic","claudeAPIKey":"synthetic","mistralKey":"synthetic","google":{"accessToken":"synthetic","projectId":""},
            "enableCustomFlags":true,"customFlags":[0]}), None).unwrap();
        point(plan.provider_mut().unwrap(), &server.origin);
        let limits = parted_limits();
        // A script asks within the limits of a preparation, one text of which is smaller than the file it names.
        let own = if script { parted(crate::native_generation::prepare::PREPARATION_LIMITS) } else { limits.compat };
        let budget = Budget::new(own, Arc::default()).unwrap();
        let user = Text::from_str("Synthetic user", &budget).unwrap();
        // The files, two of the page or one of a script, and a long text beside them.
        let count = if script { 1 } else { 2 };
        let data = "A".repeat(PROMISED_FILES / count / 3 * 4);
        let url = format!("data:image/png;base64,{data}");
        let content = "Tide. ".repeat(limits.compat.max_json_bytes / 200);
        let message = if script {
            let mut message = PromptMessage::new(Role::User, Text::from_str(&content, &budget).unwrap());
            message.multimodals = Some(vec![Multimodal { kind: MultimodalKind::Image, width: None, height: None, extra: Vec::new(),
                data: MultimodalData::Inline(Text::from_file(url, &budget).unwrap()) }]);
            message
        } else {
            let image = json!({"type":"image","base64":url});
            let raw = json!({"role":"user","content":content,"multimodals":[image, image]});
            PromptMessage::from_request_value(crate::native_generation::prepare::ir_value(&raw, 0, &budget).unwrap(), &budget).unwrap()
        };
        let request = SubRequest { mode: Text::from_str("memory", &budget).unwrap(), options: Value::Undefined, collect_plugin_stream: false,
            messages: vec![message] };
        let context = AuxContext { limits: limits.transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: false };
        let result = run(&mut plan, &request, context, &Cancellation::new()).await.unwrap();
        assert!(matches!(result, HostReply::Llm(Ok(_))), "{model}: {result:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 4, "{model}");
        for sent in &requests {
            let files = sent.body.split(|byte| *byte != b'A').filter(|run| run.len() == data.len()).count();
            assert_eq!(files, count, "{model}: {} bytes", sent.body.len());
            assert!(sent.body == requests[0].body, "{model}: a repeat differs");
        }
    } }
}

#[tokio::test]
async fn a_request_of_the_page_takes_a_large_file_through_a_trigger() {
    let mut db = database(&records(&json!({"subModel":"gpt4om","openAIKey":"synthetic"})));
    db["characters"][0]["triggerscript"] = json!([{"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Edited","valueType":"value","indent":0}]}]);
    let (_directory, mut store, intent) = stored(&db);
    let reply = json!({"choices":[{"message":{"role":"assistant","content":"Seen"}}]}).to_string();
    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")], vec![reply.into_bytes()], End::Finish)]).await;
    // More than one text of a preparation may hold.
    let url = format!("data:image/png;base64,{}", "A".repeat((60 << 20) / 3 * 4));
    let messages = json!([{"role":"system","content":"Guide"}, {"role":"user","content":"Look","multimodals":[{"type":"image","base64":url}]}]);
    let request = page_request("large-file", intent.target.expected_revision, "submodel", &messages, &json!({}));
    drop(messages);
    let mut prepared = request.capture(&mut store, AGENT).unwrap().ok().expect("a request with a file");
    point(prepared.plan.provider_mut().unwrap(), &server.origin);
    let result = prepared.execute(&Cancellation::new(), None).await;
    assert_eq!(json!(result)["result"], "Seen", "{}", json!(result));
    let requests = server.requests();
    let [sent] = requests.as_slice() else { panic!("{} requests", requests.len()) };
    let body: Json = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["messages"][0]["content"], "Edited");
    assert!(body["messages"][1]["content"].as_array().unwrap().iter().any(|part| part["image_url"]["url"] == url), "{} bytes", sent.body.len());
}

#[tokio::test]
async fn a_request_too_large_for_a_plugin_is_refused_with_the_size_of_a_page_call() {
    let server = serve(|_, _| vec![respond("500 Synthetic", &[], Vec::new(), End::Finish)]).await;
    for (model, plugins) in [
        ("pluginmodel:::synthetic", PluginCapture { aux_providers: plugin_capture("provider").aux_providers, ..Default::default() }),
        ("gpt4o", PluginCapture { replacer_before_request: 1, ..Default::default() }),
        ("gpt4o", PluginCapture { body_intercepters: 1, ..Default::default() }),
    ] {
        let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        host.plugins = Some(PluginCapture { settled: true, ..plugins });
        let mut plan = plan(&json!({"subModel":model,"requestRetrys":1,"openAIKey":"synthetic","fallbackModels":{"memory":["","echo_model"]}}),
            Some(&host)).unwrap();
        if model == "gpt4o" { point(plan.provider_mut().unwrap(), &server.origin); }
        let budget = budget();
        let user = Text::from_str("Synthetic user", &budget).unwrap();
        let port = Arc::new(HostPort::with_page_bytes(64).preparing());
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None,
            plugin_port: Some(port), hypa_v3: false };
        let request = request(&fixture("openai"), &budget);
        let result = tokio::time::timeout(Duration::from_secs(20), run(&mut plan, &request, context, &Cancellation::new())).await.unwrap();
        assert!(matches!(&result, Err(StageError::Limit(name)) if name == "page-request"), "{model}: {result:?}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn hypa_v3_ollama_http_throw_never_sends_the_summary_to_a_fallback() {
    let fixture = fixture("openai");
    let server = serve(|_, _| vec![respond("400 Bad Request", &[("Content-Type", "application/json")],
        vec![br#"{"error":"synthetic"}"#.to_vec()], End::Finish)]).await;
    let mut plan = plan(&settings(&fixture, &json!({
        "fallbackModels":{"memory":["ollama-hosted","gpt4o"]}, "ollamaURL":server.origin, "ollamaModel":"synthetic",
        "applyAdditionalParamsToAll":true, "additionalParams":[["header::X-Summary","synthetic-summary-header"],["options.temperature","0.3"],["stream","true"]]
    })), None).unwrap();
    for target in &mut plan.targets {
        if let super::Attempt::Compatible(provider) = &mut target.attempt { point(provider, &server.origin); }
    }
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: true };
    let result = run(&mut plan, &request(&fixture, &budget), context, &Cancellation::new()).await.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-summary"), Some("synthetic-summary-header"));
    let body: Json = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["options"]["temperature"], 0.3);
    assert_eq!(body["stream"], false);
    let HostReply::Llm(Err(failure)) = result else { panic!("{result:?}") };
    assert_eq!(failure.category, FailureCategory::Http);
    assert_eq!(failure.http_status, Some(400));
    assert_eq!(text(failure.sdk_message.as_ref().unwrap()), "synthetic");
}

async fn script_request(family: &str, origin: &str) -> HostReply {
    let fixture = fixture(match family { "ollama" | "ollama-cloud" | "custom" => "openai", _ => family });
    let mut settings = settings(&fixture, &json!({
        "ollamaURL":origin, "ollamaModel":"synthetic", "banCharacterset":["Hangul"],
        "fallbackModels":{"submodel":["","ollama-hosted"]}, "fallbackWhenBlankResponse":true,
    }));
    if family == "ollama" { settings["subModel"] = json!("ollama-hosted"); }
    if family == "ollama-cloud" {
        settings["subModel"] = json!("ollama-cloud");
        settings["ollamaRequestFormat"] = json!(15);
        settings["ollamaCloudModel"] = json!("synthetic-cloud");
        settings["ollamaApiKey"] = json!("synthetic-cloud-script-key");
        settings["applyAdditionalParamsToAll"] = json!(true);
        settings["additionalParams"] = json!([
            ["header::X-Api-Key","synthetic-script-override"], ["header::X-Trace","synthetic-public"],
            ["header::Api-Key","synthetic-deleted"], ["header::Api-Key","{{none}}"], ["stream","false"],
        ]);
        settings["useStreaming"] = json!(false);
    }
    if family == "custom" {
        settings["openAIKey"] = json!("synthetic-main-key");
        settings["subModel"] = json!("xcustom:::script");
        settings["customModels"] = json!([{"id":"xcustom:::script", "internalId":"synthetic-script", "format":0,
            "key":"", "url":format!("{origin}/v1/chat/completions"), "flags":[], "params":""}]);
    }
    let (_directory, snapshot) = snapshot(&settings);
    let db = effective_settings(&snapshot).unwrap();
    let options = Overrides { no_multi_gen: true, use_streaming: true, force_streaming: family == "ollama-cloud", ..Default::default() };
    let host = (family == "ollama-cloud").then(|| {
        let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        host.plugins = Some(PluginCapture { settled: true, body_intercepters: 1, ..Default::default() });
        host
    });
    let mut plan = super::resolve_script("submodel", options, &snapshot, &db, host.as_ref(), AGENT).unwrap();
    if family == "ollama-cloud" {
        let super::Attempt::Ollama(target) = &mut plan.targets[0].attempt else { panic!("expected Cloud") };
        target.cloud.as_mut().unwrap().use_loopback(origin, None);
    } else if family != "custom" {
        if let Some(provider) = plan.provider_mut() { point(provider, origin); }
    }
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let mut request = request(&fixture, &budget);
    request.mode = Text::from_str("submodel", &budget).unwrap();
    let port = host.map(|_| Arc::new(HostPort::default().preparing()));
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user,
        character_name: None, plugin_port: port.clone(), hypa_v3: false };
    let cancel = Cancellation::new();
    let pending = run(&mut plan, &request, context, &cancel);
    match port {
        Some(port) => intercept_cloud(&port, pending, true).await.unwrap(),
        None => pending.await.unwrap(),
    }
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

    let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "text/event-stream")], vec![], End::Finish)]).await;
    let result = script_request("custom", &server.origin).await;
    let HostReply::Llm(Ok(output)) = result else { panic!("silent stream: {result:?}") };
    assert_eq!(output.shape, risunest_ir::provider::OutputShape::Streamed);
    assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), [""]);
    assert_eq!(server.requests().len(), 1, "a silent stream bypasses the blank-response fallback");
}

#[tokio::test]
async fn script_aux_cloud_stream_masks_reflected_credentials_in_replies_and_failures() {
    let server = serve(|_, _| vec![
        respond("200 OK", &[("Content-Type", "application/x-ndjson")], vec![
            br#"{"message":{"content":"Echo synthetic-cloud-"},"done":false}"#.to_vec(),
            br#"{"message":{"content":"script-key synthetic-script-"},"done":false}"#.to_vec(),
            br#"{"message":{"content":"override synthetic-public synthetic-deleted end"},"done":true}"#.to_vec(),
        ], End::Finish),
        respond("403 Forbidden", &[("Content-Type", "application/json")],
            vec![br#"{"error":"Rejected synthetic-cloud-script-key"}"#.to_vec()], End::Finish),
        respond("200 OK", &[("Content-Type", "application/x-ndjson")],
            vec![br#"{"error":"Invalid synthetic-script-override synthetic-public"}"#.to_vec()], End::Finish),
    ]).await;
    let reply = script_request("ollama-cloud", &server.origin).await;
    let HostReply::Llm(Ok(output)) = reply else { panic!("unexpected Cloud reply: {reply:?}") };
    assert_eq!(output.shape, risunest_ir::provider::OutputShape::Streamed);
    assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), ["Echo [redacted] [redacted] synthetic-public synthetic-deleted end"]);
    let failure = script_request("ollama-cloud", &server.origin).await;
    let HostReply::Failed { message } = failure else { panic!("unexpected Cloud failure: {failure:?}") };
    assert_eq!(text(&message), "Rejected [redacted]");
    let failure = script_request("ollama-cloud", &server.origin).await;
    let HostReply::Failed { message } = failure else { panic!("unexpected Cloud stream failure: {failure:?}") };
    assert_eq!(text(&message), "Invalid [redacted] [redacted]");
    let requests = server.requests();
    assert_eq!(requests.len(), 3, "one request per script call");
    for request in requests {
        assert_eq!(request.header("authorization"), Some("Bearer synthetic-cloud-script-key"));
        assert_eq!(request.header("x-api-key"), Some("synthetic-script-override"));
        assert_eq!(request.header("x-trace"), Some("synthetic-public"));
        assert_eq!(request.header("api-key"), None);
        let body: Json = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["model"], "synthetic-cloud");
        assert_eq!(body["options"]["temperature"], 0.7);
    }
}

#[tokio::test]
async fn script_aux_plugin_stream_ends_without_retry_or_buffered_hooks() {
    let model = "pluginmodel:::synthetic";
    let (_directory, snapshot) = snapshot(&json!({"subModel":model, "useStreaming":false, "requestRetrys":1,
        "fallbackModels":{"submodel":["",model]}, "fallbackWhenBlankResponse":true}));
    let db = effective_settings(&snapshot).unwrap();
    let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
    host.plugins = Some(PluginCapture { settled: true, replacer_after_request: 1,
        script_providers: plugin_capture("provider").aux_providers, ..Default::default() });
    let budget = budget();
    let user = Text::from_str("Synthetic user", &budget).unwrap();
    let mut request = request(&fixture("openai"), &budget);
    request.mode = Text::from_str("submodel", &budget).unwrap();
    request.collect_plugin_stream = true;
    for outcome in ["partial-error", "open-error", "empty"] {
        let options = Overrides { no_multi_gen: true, ..Default::default() };
        let mut plan = super::resolve_script("submodel", options, &snapshot, &db, Some(&host), AGENT).unwrap();
        let port = Arc::new(HostPort::default().preparing());
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user,
            character_name: None, plugin_port: Some(port.clone()), hypa_v3: false };
        let cancel = Cancellation::new();
        let pending = run(&mut plan, &request, context, &cancel);
        tokio::pin!(pending);
        let consumer = uuid::Uuid::new_v4();
        let wait = Duration::from_secs(20);
        let offer = tokio::select! {
            result = &mut pending => panic!("expected plugin provider, got {result:?}"),
            offer = port.exchange(consumer, true, None, None, wait) => offer.unwrap(),
        };
        let HostExchange::Call { id, .. } = offer else { panic!("expected provider: {offer:?}") };
        let call = &json!(offer)["call"];
        assert_eq!(call["kind"], "provider");
        assert_eq!(call["collectStream"], true);
        let send = |index, chunk, value: Json| {
            let reply = json!({"ok":true,"value":value});
            let part = serde_json::from_value(json!({"id":id,"index":index,"chunk":chunk,"last":true,"text":reply.to_string()})).unwrap();
            port.exchange(consumer, true, Some(id), Some(part), wait)
        };
        let page = async {
            assert!(matches!(send(0, true, json!({"kind":"open"})).await.unwrap(), HostExchange::More));
            if outcome == "partial-error" {
                assert!(matches!(send(1, true, json!({"kind":"delta","value":"partial"})).await.unwrap(), HostExchange::More));
                send(2, false, json!({"kind":"error","value":"read failed"})).await
            } else if outcome == "open-error" {
                send(1, false, json!({"kind":"error","value":"read failed"})).await
            } else {
                send(1, false, json!({"kind":"end"})).await
            }
        };
        let reply = tokio::select! {
            result = &mut pending => result.unwrap(),
            extra = page => panic!("plugin stream read error discarded or replayed: {extra:?}"),
        };
        if outcome != "empty" {
            assert!(matches!(&reply, HostReply::Failed { message } if text(message) == "read failed"),
                "{outcome}: plugin stream read error discarded or replayed: {reply:?}");
        } else {
            let HostReply::Llm(Ok(output)) = reply else { panic!("empty plugin stream: {reply:?}") };
            assert_eq!(output.shape, risunest_ir::provider::OutputShape::Streamed);
            assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), [""]);
        }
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
async fn memory_summaries_extract_only_for_chat_when_neither_model_sends_a_schema() {
    let content = r#"{"answer":"The tide rose."}"#;
    for (family, model, expected) in [("openai", "gpt-5.4-pro", "The tide rose."), ("mistral", "mistral-small-latest", content)] {
        let fixture = fixture(family);
        let mut plan = plan(&settings(&fixture, &json!({
            "subModel":model, "jsonSchemaEnabled":true, "extractJson":"answer",
            "jsonSchema":"interface Summary {\n    answer: string; // {{char}}\n}",
        })), None).unwrap();
        let body = json!({"choices":[{"message":{"role":"assistant","content":content}}]});
        let server = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
            vec![serde_json::to_vec(&body).unwrap()], End::Finish)]).await;
        point(plan.provider_mut().unwrap(), &server.origin);
        let budget = budget();
        let user = Text::from_str("Synthetic user", &budget).unwrap();
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user,
            character_name: None, plugin_port: None, hypa_v3: false };
        let reply = run(&mut plan, &request(&fixture, &budget), context, &Cancellation::new()).await.unwrap();
        let HostReply::Llm(Ok(output)) = reply else { panic!("{model}: {reply:?}") };
        assert_eq!(output.texts.iter().map(text).collect::<Vec<_>>(), [expected], "{model}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{model}");
        let sent: Json = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(sent["model"], model);
        assert!(sent.get("response_format").is_none(), "{model}");
    }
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
    let context = AuxContext { limits: OwnerLimits::production().transport, budget: &budget, user_name: &user, character_name: None, plugin_port: None, hypa_v3: false };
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
