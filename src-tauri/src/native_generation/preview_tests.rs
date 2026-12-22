use super::commands::{self, Preview, PreviewRequest};
use super::{memory_http::OPENAI_MEMORY_LOOPBACK, ollama_transport_tests::generation::loopback::{respond, serve, End}};
use crate::persistent_store::{commands::with_store, PersistentStore, PersistentStoreState, StoreError};
use serde_json::{json, Value};
use tauri::{test::MockRuntime, AppHandle, Manager};

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json");

// Fields drop in order: the app and its store close before the directory is removed.
struct Harness { app: crate::test_app::MockApp, _directory: tempfile::TempDir }

/// Everything a preview could write: the revision, the stored records, every device setting (the generation journal
/// among them) and the listed generations.
#[derive(Debug, PartialEq)]
struct Stored { revision: i64, root: Value, preset: Value, character: Value, conversation: Value, settings: Vec<(String, rusqlite::types::Value)> }

fn setup(root: &Value, preset: &Value, character: &Value) -> Harness {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, root).unwrap();
    store.replace_put_presets(&stage.staging_id, std::slice::from_ref(preset)).unwrap();
    store.replace_add_characters(&stage.staging_id, std::slice::from_ref(character)).unwrap();
    store.replace_commit(&stage.staging_id, Some(0)).unwrap();
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::with_test_store(store));
    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    Harness { app, _directory: directory }
}

impl Harness {
    fn handle(&self) -> AppHandle<MockRuntime> { self.app.handle().clone() }
    fn request(&self, kind: &str, host: Option<Value>) -> PreviewRequest {
        self.preview_request(kind, host, None)
    }
    fn preview_request(&self, kind: &str, host: Option<Value>, operation: Option<&str>) -> PreviewRequest {
        let state = self.app.state::<PersistentStoreState>();
        let (revision, library, authority) = with_store(state, |store| Ok((store.revision()?, store.library_identity()?, store.lww_binding_authority()?))).unwrap();
        let mut request = json!({ "characterId": "character", "conversationId": "conversation", "expectedRevision": revision,
            "libraryIdentity": library, "bindingAuthority": authority, "effectivePresetId": "preset-a", "intent": { "kind": "ordinary" }, "kind": kind });
        if let Some(host) = host { request["host"] = host; }
        if let Some(operation) = operation { request["operation"] = json!(operation); }
        serde_json::from_value(request).unwrap()
    }
    async fn stored(&self) -> Stored {
        assert!(commands::active(self.handle()).await.unwrap().is_empty(), "a preview listed a generation");
        let state = self.app.state::<PersistentStoreState>();
        with_store(state, |store| {
            let settings = {
                let connection = store.device_store().unwrap().connection();
                let mut statement = connection.prepare("SELECT key, value FROM device_settings ORDER BY key").unwrap();
                let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
                rows.collect::<Result<Vec<_>, _>>().unwrap()
            };
            Ok(Stored {
                revision: store.revision()?,
                root: store.read_root(None)?.value,
                preset: store.read_preset("preset-a", None)?.unwrap().value,
                character: store.read_character("character", None)?.unwrap().value,
                conversation: store.read_conversation("character", "conversation", None)?.unwrap().value,
                settings,
            })
        }).unwrap()
    }
}

fn oracle() -> Value {
    use sha2::{Digest, Sha256};
    let oracle: Value = serde_json::from_slice(EXPECTED).unwrap();
    assert_eq!(oracle["fixtureSha256"], hex::encode(Sha256::digest(CASES)));
    oracle
}

// The first capture keeps the whole stored root; later ones keep what differs from it.
fn records(first: &Value, result: &Value) -> (Value, Value, Value) {
    let mut root = first["database"]["root"].clone();
    let changes = &result["database"]["rootChanges"];
    if let Some(removed) = changes["removed"].as_array() {
        for key in removed { root.as_object_mut().unwrap().remove(key.as_str().unwrap()); }
    }
    if let Some(set) = changes["set"].as_object() { root.as_object_mut().unwrap().extend(set.clone()); }
    (root, result["database"]["preset"].clone(), result["database"]["character"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_wired_family_previews_the_typescript_prompt_and_body_and_stores_nothing() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "openai-compatible-reverse-proxy", "openai-direct-stream", "openai-responses", "openrouter", "nanogpt", "deepseek",
        "anthropic-direct", "anthropic-reverse-proxy", "gemini-flash", "ollama-hosted", "ollama-cloud", "mistral-direct",
        "mistral-reverse-proxy", "ollama-cloud-messages", "ollama-cloud-chat", "gemini-legacy", "gemini-reverse-proxy",
        "gemini-count-api", "kobold", "ooba", "mancer", "novelai", "openai-legacy-instruct", "echo", "cohere-direct",
        "ollama-hosted-escape-stream", "openai-direct-escape-stream", "openai-direct-multigen",
        "reverse-proxy-responses", "ollama-cloud-responses", "custom-openai", "custom-openai-responses", "custom-anthropic",
        "custom-gemini", "custom-cohere", "custom-mistral", "proxy-ooba-openai", "proxy-ooba-mistral",
        "anthropic-direct-image", "gemini-flash-image", "mistral-direct-image", "openai-compatible-reverse-proxy-image",
        "ollama-hosted-image", "ollama-cloud-image", "echo-image",
        "tool-replay-chat", "tool-replay-responses", "tool-replay-gemini", "tool-replay-anthropic", "tool-replay-mistral",
        "ollama-cbs-host",
        "ollama-hosted-prebuilt-assets",
        "openai-schema", "openai-responses-schema", "gemini-schema",
    ]);
    let first = &cases[0]["result"];
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let host = result.get("host").cloned();
        let (root, preset, character) = records(first, result);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        // The count API answers each text with the total TS received for it, in the order TS asked.
        let counts = result["counts"].as_array().cloned().unwrap_or_default();
        let count_server = serve(|_, _| counts.iter().map(|count| respond("200 OK", &[("content-type", "application/json")],
            vec![json!({ "totalTokens": count["totalTokens"] }).to_string().into_bytes()], End::Finish)).collect()).await;
        let count_origin = url::Url::parse(&count_server.origin).unwrap();
        let prompt = OPENAI_MEMORY_LOOPBACK.scope(count_origin.clone(), commands::preview(harness.handle(), harness.request("prompt", host.clone()))).await;
        let prompt = match prompt {
            Ok(Preview::Prompt { prompt }) => prompt.get().to_owned(),
            Ok(Preview::Unsupported { unsupported }) => panic!("{id}: prompt preview refused as {unsupported}"),
            Ok(_) => panic!("{id}: prompt preview did not return a prompt"),
            Err(error) => panic!("{id}: prompt preview failed: {error:?}"),
        };
        assert_eq!(serde_json::from_str::<Value>(&prompt).unwrap(), result["prompt"], "{id}: prompt");
        assert_eq!(prompt, serde_json::to_string(&result["prompt"]).unwrap(), "{id}: prompt text");
        let body = match OPENAI_MEMORY_LOOPBACK.scope(count_origin, commands::preview(harness.handle(), harness.request("body", host))).await {
            Ok(Preview::Body { body }) => body,
            Ok(Preview::Unsupported { unsupported }) => panic!("{id}: body preview refused as {unsupported}"),
            Ok(Preview::Failure { failure }) => panic!("{id}: body preview failed: {:?} {:?}", failure.category, failure.field),
            Ok(_) => panic!("{id}: body preview did not return a body"),
            Err(error) => panic!("{id}: body preview failed: {error:?}"),
        };
        if let Some(escaped) = result["body"].as_str() {
            // An escaping character's body preview is escaped text; unescaped, it is the buffered request.
            assert_eq!(body, escaped, "{id}: escaped body text");
            let unescaped: String = body.chars().map(|unit| match unit {
                '\u{e9b8}' => '{', '\u{e9b9}' => '}', '\u{e9ba}' => '(', '\u{e9bb}' => ')', unit => unit }).collect();
            let request: Value = serde_json::from_str(&unescaped).unwrap();
            let stream = if preset["aiModel"] == "ollama-hosted" { &request["stream"] } else { &request["body"]["stream"] };
            assert_eq!(stream, &json!(false), "{id}: buffered request");
        } else {
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), result["body"], "{id}: body");
            assert_eq!(body, serde_json::to_string(&result["body"]).unwrap(), "{id}: body text");
        }
        let asked = count_server.requests();
        assert_eq!(asked.len(), counts.len(), "{id}: count requests");
        for (request, count) in asked.iter().zip(&counts) {
            let path = count["url"].as_str().unwrap().strip_prefix("https://generativelanguage.googleapis.com").unwrap();
            assert_eq!((request.method.as_str(), request.path.as_str()), (count["method"].as_str().unwrap(), path), "{id}");
            assert_eq!(std::str::from_utf8(&request.body).unwrap(), count["body"].as_str().unwrap(), "{id}");
        }
        assert_eq!(harness.stored().await, before, "{id}: stored state");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openrouter_free_preview_resolves_only_the_body() {
    use super::openai_transport::OPENROUTER_LOOPBACK;
    use crate::persistent_store::generation::preparation_tests::openrouter_catalog;
    let (root, mut preset, character) = case_records("openrouter");
    preset["openrouterRequestModel"] = json!("risu/free");
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let server = serve(|_, _| vec![
        respond("200 OK", &[("Content-Type", "application/json")], vec![serde_json::to_vec(&openrouter_catalog()).unwrap()], End::Finish),
        respond("401 Unauthorized", &[("Content-Type", "application/json")],
            vec![serde_json::to_vec(&json!({"error":{"message":root["openrouterKey"]}})).unwrap()], End::Finish),
    ]).await;
    let preview = |kind| OPENROUTER_LOOPBACK.scope(server.origin.clone(), commands::preview(harness.handle(), harness.request(kind, None)));
    assert!(matches!(preview("prompt").await, Ok(Preview::Prompt { .. })));
    assert!(server.requests().is_empty());
    let body = preview("body").await;
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("GET", "/api/v1/models"));
    let Ok(Preview::Body { body }) = body else { panic!("expected an OpenRouter body preview") };
    let request: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(request["url"], "https://openrouter.ai/api/v1/chat/completions");
    assert_eq!(request["body"]["model"], "synthetic/first");
    assert_eq!(request["body"]["stream"], false);
    let Ok(Preview::Failure { failure }) = preview("body").await else { panic!("expected a catalog failure") };
    assert!(!serde_json::to_string(&failure).unwrap().contains(root["openrouterKey"].as_str().unwrap()));
    assert_eq!(server.requests().len(), 2);
    assert_eq!(harness.stored().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gemini_image_body_preview_is_buffered_and_read_only() {
    for (model, enabled) in [("gemini-2.5-flash-image", false), ("gemini-flash-lite-latest", true)] {
        let (mut root, mut preset, character) = case_records("gemini-flash");
        root["useStreaming"] = json!(true);
        preset["aiModel"] = json!(model);
        preset["outputImageModal"] = json!(enabled);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
            else { panic!("{model}: no image preview") };
        let request: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["body"]["generation_config"]["responseModalities"], json!(["TEXT","IMAGE"]), "preview image modalities: {model}");
        assert!(request["url"].as_str().unwrap().contains(&format!("/{model}:generateContent?")));
        assert_eq!(harness.stored().await, before, "{model}: preview changed the store");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_gemini_previews_global_parameters_at_the_fixed_endpoint() {
    let (mut root, preset, character) = case_records("gemini-flash");
    root["additionalParams"] = json!([["model","body-model"],["header::X-Trace","synthetic-trace"]]);
    for enabled in [true, false] {
        root["applyAdditionalParamsToAll"] = json!(enabled);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
            else { panic!("no direct Gemini preview") };
        let request: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["body"]["model"].as_str(), enabled.then_some("body-model"), "Gemini preview parameter");
        assert_eq!(request["headers"]["X-Trace"].as_str(), enabled.then_some("synthetic-trace"));
        assert_eq!(request["url"], "https://generativelanguage.googleapis.com/v1beta/models/gemini-flash-latest:generateContent?key=synthetic-preview-gemini-key-2c7e");
        assert_eq!(harness.stored().await, before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn novellist_previews_the_buffered_ain_request() {
    let (mut root, mut preset, mut character) = case_records("novelai");
    preset["aiModel"] = json!("novellist");
    preset["bias"] = json!([["rain\\nfall",-2]]);
    character["bias"] = json!([["晴れ",3]]);
    root["novellistAPI"] = json!("synthetic-novellist-key");
    for first_system in [false, true] {
        if first_system {
            preset["enableCustomFlags"] = json!(true);
            preset["customFlags"] = json!([7]);
        }
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
            else { panic!("no NovelList preview") };
        let request: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["url"], "https://api.tringpt.com//api");
        assert_eq!(request["headers"]["Authorization"], "Bearer synthetic-novellist-key");
        assert_eq!(request["body"]["model"], "supertrin");
        assert_eq!(request["body"]["logit_bias"], "rain\nfall<<|>>晴れ");
        assert_eq!(request["body"]["logit_bias_values"], "-2|3");
        let text = request["body"]["text"].as_str().unwrap();
        assert_eq!(text.starts_with("Synthetic main.\n\nSynthetic description.\n\nSynthetic persona."), first_system, "{text}");
        assert!(text.ends_with("NaN"));
        assert_eq!(harness.stored().await, before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vertex_body_preview_redacts_the_stored_bearer() {
    let (mut root, mut preset, character) = case_records("gemini-flash");
    preset["aiModel"] = json!("gemini-2.5-flash-vertex");
    root["google"]["projectId"] = json!("synthetic-preview");
    root["vertexRegion"] = json!("global");
    root["vertexAccessToken"] = json!("synthetic-preview-bearer");
    root["vertexAccessTokenExpires"] = json!(4_102_444_800_000_i64);
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
        else { panic!("no Vertex body preview") };
    assert!(!body.contains("synthetic-preview-bearer"));
    let request: Value = serde_json::from_str(&body).unwrap();
    assert!(request["headers"]["Authorization"] == "Bearer [redacted]");
    assert!(harness.stored().await == before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_batch_preview_keeps_the_original_messages_body_and_custom_key() {
    let (mut root, preset, character) = case_records("custom-anthropic");
    root["claudeBatching"] = json!(true);
    root["claudeAPIKey"] = json!("unused-global-key");
    root["customModels"][0].as_object_mut().unwrap().remove("key");
    for streamed in [false, true] {
        root["useStreaming"] = json!(streamed);
        let harness = setup(&root, &preset, &character);
        let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
            else { panic!("missing Anthropic batch preview") };
        let request: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["body"]["stream"], streamed, "batch preview stream flag");
        assert!(request["body"]["messages"].is_array());
        assert_eq!(request["headers"]["x-api-key"], "");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ollama_parameters_preview_keeps_explicit_headers_and_omits_deleted_credentials() {
    for id in ["ollama-hosted", "ollama-cloud", "ollama-cloud-chat", "ollama-cloud-messages"] {
        let (mut root, preset, character) = case_records(id);
        for name in ["ollamaApiKey", "openAIKey", "claudeAPIKey"] { root[name] = json!(format!("unused-{name}")); }
        root["applyAdditionalParamsToAll"] = json!(true);
        root["additionalParams"] = json!([
            ["header::Authorization","{{none}}"], ["header::X-Synthetic","preview-value"],
            ["options.seed","27"], ["stream","true"],
        ]);
        let harness = setup(&root, &preset, &character);
        let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
            else { panic!("{id}: no preview") };
        let request: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["headers"]["X-Synthetic"], "preview-value", "{id}: header");
        assert!(request["headers"].get("Authorization").is_none() && !body.contains("unused-"), "{id}");
        assert_eq!(request["body"]["options"]["seed"], 27, "{id}");
        // OpenAI Chat forces the selected delivery mode after applying additional parameters.
        assert_eq!(request["body"]["stream"], id != "ollama-cloud-chat", "{id}: preview stream override");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_model_previews_exclude_global_credentials_when_the_key_is_missing_or_empty() {
    for (id, url) in [
        ("custom-openai", "https://api.openai.com/v1/chat/completions"),
        ("custom-openai-responses", "https://api.openai.com/v1/responses"),
        ("custom-anthropic", "https://api.anthropic.com/v1/messages"),
        ("custom-gemini", "https://generativelanguage.googleapis.com/v1beta"),
        ("custom-cohere", "https://api.cohere.com/v1/chat"),
        ("custom-mistral", "https://api.mistral.ai/v1/chat/completions"),
    ] {
        let (mut root, preset, character) = case_records(id);
        for name in ["openAIKey", "claudeAPIKey", "mistralKey", "cohereAPIKey"] {
            root[name] = json!(format!("unused-{name}"));
        }
        root["google"] = json!({"accessToken":"unused-google"});
        for missing in [true, false] {
            let model = &mut root["customModels"][0];
            model["url"] = json!(if missing { "https://synthetic.invalid/request" } else { url });
            if missing { model.as_object_mut().unwrap().remove("key"); } else { model["key"] = json!(""); }
            let harness = setup(&root, &preset, &character);
            let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
                else { panic!("{id}: no preview") };
            assert!(!body.contains("unused-"), "{id}, missing={missing}");
            let request: Value = serde_json::from_str(&body).unwrap();
            match id {
                "custom-gemini" => assert!(request["url"].as_str().unwrap().ends_with("?key=")),
                "custom-anthropic" => assert_eq!(request["headers"]["x-api-key"], ""),
                _ => assert_eq!(request["headers"]["Authorization"], "Bearer ", "{id}"),
            }
        }
    }
}

fn case_records(id: &str) -> (Value, Value, Value) {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let case = cases.iter().find(|case| case["id"] == id).unwrap();
    records(&cases[0]["result"], &case["result"])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_minilm_previews_defer_only_with_stored_hypa_memory() {
    let corpus: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let base = &corpus["base"];
    let ranked = corpus["cases"].as_array().unwrap().iter().find(|case| case["id"] == "legacy-hypa-ranked-stored-resume").unwrap();
    let server = serve(|_, _| vec![]).await;
    let mut root = base["root"].clone();
    root["ollamaURL"] = json!(server.origin);
    root["hypaMemory"] = json!(true);
    root.as_object_mut().unwrap().remove("hypaModel");
    let mut conversation = base["conversation"].clone();
    conversation["message"] = base["messages"].clone();
    for stored in [false, true] {
        let mut preset = base["preset"].clone();
        if stored {
            conversation["supaMemoryData"] = ranked["conversation"]["supaMemoryData"].clone();
            preset["maxContext"] = ranked["preset"]["maxContext"].clone();
        }
        let mut character = base["character"].clone();
        character["chats"] = json!([conversation]);
        for selected in [None, Some("MiniLM"), Some("bgeM3KoGPU")] {
            let mut root = root.clone();
            if let Some(model) = selected { root["hypaModel"] = json!(model); }
            let harness = setup(&root, &preset, &character);
            let before = harness.stored().await;
            for kind in ["prompt", "body"] {
                let reply = commands::preview(harness.handle(), harness.request(kind, None)).await.unwrap();
                if stored {
                    assert!(matches!(reply, Preview::Unsupported { unsupported } if unsupported == "memory-cache"),
                        "ranked local model must defer before preparation: {kind}, selected={selected:?}");
                } else {
                    assert!(matches!((kind, reply), ("prompt", Preview::Prompt { .. }) | ("body", Preview::Body { .. })),
                        "no saved Hypa memory: {kind}, selected={selected:?}");
                }
            }
            assert_eq!(harness.stored().await, before);
        }
    }
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trigger_search_previews_require_an_embedding_cache_before_effects() {
    let (mut root, preset, mut character) = case_records("ollama-hosted");
    root["hypaModel"] = json!("custom");
    root["hypaCustomSettings"] = json!({"url":"","model":"synthetic-embedding","key":""});
    character["lowLevelAccess"] = json!(true);
    for effect in [
        json!({"type":"v2CheckSimilarity","source":"q","sourceType":"value","value":"a§b","valueType":"value","outputVar":"sim","indent":0}),
        json!({"type":"triggerlua","code":"onStart = async(function(id) similarity(id, 'q', {'only'}):await() end)"}),
    ] {
        character["triggerscript"] = json!([{"comment":"","type":"start","conditions":[],"effect":[effect]}]);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        for kind in ["prompt", "body"] {
            let result = commands::preview(harness.handle(), harness.request(kind, None)).await.unwrap();
            assert!(matches!(result, Preview::Unsupported { unsupported } if unsupported == "memory-cache"), "{kind}");
        }
        assert_eq!(harness.stored().await, before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_previews_skip_display_listeners() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "ollama-hosted").unwrap()["result"];
    let (mut root, preset, mut character) = records(&cases[0]["result"], result);
    root["useStreaming"] = json!(true);
    root["streamingDeferDisplayProcessing"] = json!(false);
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    character["triggerscript"] = json!([{ "comment": "", "type": "manual", "conditions": [], "effect": [{
        "type": "triggerlua", "code": "listenEdit('editDisplay', function(id, value) return 'display only' end)"
    }] }]);
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false,
        "plugins": { "settled": true, "editProcess": 0, "editOutput": 0, "editDisplay": 1, "replacerBeforeRequest": 0,
            "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 } });
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let prompt = match commands::preview(harness.handle(), harness.request("prompt", Some(host.clone()))).await.unwrap() {
        Preview::Prompt { prompt } => prompt,
        Preview::Unsupported { unsupported } => panic!("streaming prompt preview refused as {unsupported}"),
        _ => panic!("expected a streaming prompt preview"),
    };
    assert_eq!(serde_json::from_str::<Value>(prompt.get()).unwrap(), result["prompt"]);
    let body = match commands::preview(harness.handle(), harness.request("body", Some(host))).await.unwrap() {
        Preview::Body { body } => body,
        Preview::Unsupported { unsupported } => panic!("streaming body preview refused as {unsupported}"),
        _ => panic!("expected a streaming body preview"),
    };
    let mut expected = result["body"].clone();
    expected["stream"] = json!(true);
    expected["body"]["stream"] = json!(true);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
    assert_eq!(harness.stored().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_schema_only_fails_the_body_preview_and_stores_nothing() {
    let (root, mut preset, character) = case_records("openai-schema");
    preset["jsonSchema"] = json!("{");
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    assert!(matches!(commands::preview(harness.handle(), harness.request("prompt", None)).await, Ok(Preview::Prompt { .. })));
    let Ok(Preview::Failure { failure }) = commands::preview(harness.handle(), harness.request("body", None)).await
        else { panic!("invalid schema should produce a request diagnostic") };
    assert_eq!(failure.category, "type");
    assert_eq!(failure.stage.as_deref(), Some("request"));
    assert_eq!(failure.field.as_deref(), Some("json-schema"));
    assert!(failure.sdk_message.is_some_and(|message| !message.is_empty()));
    assert_eq!(harness.stored().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_above_the_history_bound_is_an_error_and_stores_nothing() {
    let (root, preset, character) = case_records("openai-compatible-reverse-proxy");
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    for kind in ["prompt", "body"] {
        let error = commands::preview_limited(harness.handle(), harness.request(kind, None), 64).await.err();
        assert!(matches!(&error, Some(StoreError::Validation { message }) if message == "native-generation:preview-limit"), "{kind}: {error:?}");
        assert!(matches!(commands::preview_limited(harness.handle(), harness.request(kind, None), 1 << 20).await,
            Ok(Preview::Prompt { .. } | Preview::Body { .. })), "{kind}");
    }
    assert_eq!(harness.stored().await, before);
}

fn hook_setup(id: &str) -> Harness {
    let (mut root, preset, character) = case_records(id);
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    if id == "ollama-hosted" { root["useStreaming"] = json!(true); }
    if id == "openai-direct-escape-stream" { root["openAIKey"] = json!(""); }
    setup(&root, &preset, &character)
}

fn hook_host(process: bool, before: bool, after: bool) -> Value {
    json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false,
        "plugins": { "settled": true, "editProcess": u32::from(process), "editOutput": 0,
            "replacerBeforeRequest": u32::from(before), "replacerAfterRequest": u32::from(after),
            "chatOutput": 0, "bodyIntercepters": 0 } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_preview_with_a_before_request_hook_is_refused_before_preparation_and_stores_nothing() {
    let harness = hook_setup("ollama-hosted");
    let before = harness.stored().await;
    let host = hook_host(false, true, false);
    let after = commands::preview(harness.handle(), harness.request("body", Some(hook_host(false, false, true)))).await.unwrap();
    let Preview::Body { body } = after else { panic!("after-only needs no native port") };
    let actual: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(actual["stream"], true);
    assert_eq!(actual["body"]["stream"], true);
    let refused = commands::preview(harness.handle(), harness.request("body", Some(host.clone()))).await.unwrap();
    assert_eq!(serde_json::to_value(refused).unwrap(), json!({ "unsupported": "plugins.beforeRequest" }));
    // The prompt is the machine's list before request replacers, as TS shows it.
    assert!(matches!(commands::preview(harness.handle(), harness.request("prompt", Some(host.clone()))).await, Ok(Preview::Prompt { .. })));
    let process = hook_host(true, false, false);
    for kind in ["prompt", "body"] {
        let refused = commands::preview(harness.handle(), harness.request(kind, Some(process.clone()))).await.unwrap();
        assert_eq!(serde_json::to_value(refused).unwrap(), json!({ "unsupported": "plugins.editProcess" }));
    }
    assert_eq!(harness.stored().await, before);

    // Preview hooks cannot serve the callbacks of a nested summary request.
    let (mut root, mut preset, mut character) = case_records("ollama-hosted");
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    let server = serve(|_, _| Vec::new()).await;
    root["ollamaURL"] = json!(server.origin);
    root["supaModelType"] = json!("subModel");
    preset["subModel"] = json!("ollama-hosted");
    character["supaMemory"] = json!(true);
    let host = hook_host(false, false, true);
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    for kind in ["prompt", "body"] {
        let refused = commands::preview(harness.handle(), harness.request(kind, Some(host.clone()))).await.unwrap();
        assert_eq!(serde_json::to_value(refused).unwrap(), json!({ "unsupported": "plugins" }), "{kind}");
    }
    assert_eq!(harness.stored().await, before);
}

// Serve the same operation-specific exchanges as the page. None simulates losing the document mid-call.
async fn hooked(harness: &Harness, kind: &str, host: Value, mut reply: impl FnMut(&Value) -> Option<Value>) -> Preview {
    use super::host_port::HostExchange;
    use crate::native_script::input_host::{self, HostEnd};
    let operation = uuid::Uuid::new_v4().to_string();
    let consumer = uuid::Uuid::new_v4().to_string();
    let request = harness.preview_request(kind, Some(host), Some(&operation));
    let task = tokio::spawn(commands::preview(harness.handle(), request));
    let exchange = |holding, answer, end| input_host::exchange(commands::previews(), &operation, &consumer, true,
        holding, answer, Some(25_000), end);
    let mut next = exchange(None, None, None).await.unwrap();
    assert!(matches!(next, HostExchange::Call { .. }), "expected preview hook");
    while let HostExchange::Call { id, .. } = next {
        let Some(answer) = reply(&serde_json::to_value(&next).unwrap()["call"]) else {
            exchange(Some(id), None, Some(HostEnd::Close)).await.unwrap();
            break;
        };
        let part = json!({"id":id,"index":0,"last":true,"text":answer.to_string()});
        next = exchange(Some(id), Some(serde_json::from_value(part).unwrap()), None).await.unwrap();
        assert!(matches!(next, HostExchange::Call { .. } | HostExchange::Closed), "preview exchange stalled");
    }
    tokio::time::timeout(std::time::Duration::from_secs(60), task).await.expect("preview did not finish").unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_hooks_transform_prompt_and_body_in_order() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    for (id, kind) in [
        ("ollama-hosted-escape-stream", "prompt"),
        ("ollama-hosted-escape-stream", "body"),
        ("openai-direct-escape-stream", "body"),
        ("openai-legacy-instruct", "body"),
        ("echo", "body"),
    ] {
        let result = &cases.iter().find(|case| case["id"] == id).unwrap()["result"];
        let harness = hook_setup(id);
        let stored = harness.stored().await;
        let mut edited = false;
        let mut requested = false;
        // The page applies afterRequest to the returned string. A native call would run it twice.
        let preview = hooked(&harness, kind, hook_host(true, true, true), |call| {
            match call["kind"].as_str().unwrap() {
                "script" => {
                    assert!(!requested);
                    assert_eq!(call["mode"], "editprocess");
                    if call["text"] == "First question." {
                        assert!(!edited);
                        edited = true;
                        return Some(json!({"ok":true,"value":"Processed."}));
                    }
                    Some(json!({"ok":true}))
                }
                "replacerBeforeRequest" => {
                    assert!(kind == "body" && edited && !requested);
                    requested = true;
                    assert_eq!(call["mode"], "model");
                    let mut messages = call["messages"].clone();
                    let rows = messages.as_array_mut().unwrap();
                    assert!(rows.iter().any(|message| message["content"] == "Second question with {escaped} braces."));
                    let row = rows.iter_mut().find(|message| message["content"] == "Processed.").expect("editprocess reaches beforeRequest");
                    row["content"] = json!("Replaced {once}.");
                    Some(json!({"ok":true,"value":messages}))
                }
                _ => panic!("unexpected preview hook"),
            }
        }).await;
        match preview {
            Preview::Prompt { prompt } if kind == "prompt" => {
                let mut expected = result["prompt"].clone();
                let question = expected.as_array_mut().unwrap().iter_mut().find(|message| message["memo"] == "message-a").unwrap();
                question["content"] = json!("Processed.");
                assert_eq!(serde_json::from_str::<Value>(prompt.get()).unwrap(), expected);
            }
            Preview::Body { body } if kind == "body" => {
                assert!(requested, "beforeRequest runs even for a fixed preview");
                let replacement = "Replaced \u{e9b8}once\u{e9b9}.";
                if id == "openai-direct-escape-stream" {
                    assert!(body.contains(replacement), "compatible preview uses replaced messages");
                } else {
                    let expected = match result["body"].as_str() {
                        Some(body) => body.replace("First question.", replacement),
                        None => result["body"].to_string(),
                    };
                    assert!(body == expected, "preview returns the escaped provider body");
                }
            }
            _ => panic!("expected {kind} for {id}"),
        }
        assert_eq!(harness.stored().await, stored);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn echo_rejects_system_only_body() {
    let (mut root, mut preset, character) = case_records("echo");
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    preset["enableCustomFlags"] = json!(true);
    preset["customFlags"] = json!([7]);
    let harness = setup(&root, &preset, &character);
    let stored = harness.stored().await;
    let preview = hooked(&harness, "body", hook_host(false, true, false), |call| {
        assert_eq!(call["kind"], "replacerBeforeRequest");
        Some(json!({"ok":true,"value":[{"role":"system","content":"Synthetic instruction."}]}))
    }).await;
    let Preview::Failure { failure } = preview else { panic!("Echo Body accepted system-only messages") };
    assert!(failure.sdk_message.as_deref().unwrap().contains("role"));
    assert_eq!(harness.stored().await, stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_hooks_fail_without_replay() {
    let harness = hook_setup("ollama-hosted");
    let host = hook_host(false, true, true);
    let stored = harness.stored().await;
    for lost in [false, true] {
        let mut called = false;
        let preview = hooked(&harness, "body", host.clone(), |call| {
            assert!(!called, "failed preview callback replayed");
            called = true;
            assert_eq!(call["kind"], "replacerBeforeRequest");
            (!lost).then(|| json!({"ok":false,"message":"Synthetic callback failure"}))
        }).await;
        let Preview::Failure { failure } = preview else { panic!("failed preview must not fall back") };
        if !lost {
            assert_eq!(failure.category, "plugin");
            assert_eq!(failure.sdk_message.as_deref(), Some("Synthetic callback failure"));
        }
        assert_eq!(harness.stored().await, stored);
    }
}
