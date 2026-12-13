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
    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-preview-test").unwrap();
    Harness { app, _directory: directory }
}

impl Harness {
    fn handle(&self) -> AppHandle<MockRuntime> { self.app.handle().clone() }
    fn request(&self, kind: &str, host: Option<Value>) -> PreviewRequest {
        let state = self.app.state::<PersistentStoreState>();
        let (revision, library, authority) = with_store(state, |store| Ok((store.revision()?, store.library_identity()?, store.lww_binding_authority()?))).unwrap();
        let mut request = json!({ "characterId": "character", "conversationId": "conversation", "expectedRevision": revision,
            "libraryIdentity": library, "bindingAuthority": authority, "effectivePresetId": "preset-a", "intent": { "kind": "ordinary" }, "kind": kind });
        if let Some(host) = host { request["host"] = host; }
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
    ]);
    let first = &cases[0]["result"];
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let (root, preset, character) = records(first, result);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        // The count API answers each text with the total TS received for it, in the order TS asked.
        let counts = result["counts"].as_array().cloned().unwrap_or_default();
        let count_server = serve(|_, _| counts.iter().map(|count| respond("200 OK", &[("content-type", "application/json")],
            vec![json!({ "totalTokens": count["totalTokens"] }).to_string().into_bytes()], End::Finish)).collect()).await;
        let count_origin = url::Url::parse(&count_server.origin).unwrap();
        let prompt = OPENAI_MEMORY_LOOPBACK.scope(count_origin.clone(), commands::preview(harness.handle(), harness.request("prompt", None))).await;
        let prompt = match prompt {
            Ok(Preview::Prompt { prompt }) => prompt.get().to_owned(),
            Ok(Preview::Unsupported { unsupported }) => panic!("{id}: prompt preview refused as {unsupported}"),
            Ok(_) => panic!("{id}: prompt preview did not return a prompt"),
            Err(error) => panic!("{id}: prompt preview failed: {error:?}"),
        };
        assert_eq!(serde_json::from_str::<Value>(&prompt).unwrap(), result["prompt"], "{id}: prompt");
        assert_eq!(prompt, serde_json::to_string(&result["prompt"]).unwrap(), "{id}: prompt text");
        let body = match OPENAI_MEMORY_LOOPBACK.scope(count_origin, commands::preview(harness.handle(), harness.request("body", None))).await {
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
async fn novellist_previews_the_buffered_ain_request() {
    let (mut root, mut preset, character) = case_records("novelai");
    preset["aiModel"] = json!("novellist");
    root["novellistAPI"] = json!("synthetic-novellist-key");
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let Ok(Preview::Body { body }) = commands::preview(harness.handle(), harness.request("body", None)).await
        else { panic!("no NovelList preview") };
    let request: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(request["url"], "https://api.tringpt.com//api");
    assert_eq!(request["headers"]["Authorization"], "Bearer synthetic-novellist-key");
    assert_eq!(request["body"]["model"], "supertrin");
    assert!(request["body"]["text"].as_str().unwrap().ends_with("NaN"));
    assert_eq!(harness.stored().await, before);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_preview_with_a_before_request_hook_is_refused_before_preparation_and_stores_nothing() {
    // Ollama runs a before-request hook natively, so only the preview refuses it.
    let (mut root, preset, character) = case_records("ollama-hosted");
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false,
        "plugins": { "settled": true, "editProcess": 0, "editOutput": 0, "replacerBeforeRequest": 1, "replacerAfterRequest": 0,
            "chatOutput": 0, "bodyIntercepters": 0 } });
    let refused = commands::preview(harness.handle(), harness.request("body", Some(host.clone()))).await.unwrap();
    assert_eq!(serde_json::to_value(refused).unwrap(), json!({ "unsupported": "plugins.beforeRequest" }));
    // The prompt is the machine's list before any hook, as TS shows it.
    assert!(matches!(commands::preview(harness.handle(), harness.request("prompt", Some(host.clone()))).await, Ok(Preview::Prompt { .. })));
    let mut process = host;
    process["plugins"]["editProcess"] = json!(1);
    process["plugins"]["replacerBeforeRequest"] = json!(0);
    for kind in ["prompt", "body"] {
        let refused = commands::preview(harness.handle(), harness.request(kind, Some(process.clone()))).await.unwrap();
        assert_eq!(serde_json::to_value(refused).unwrap(), json!({ "unsupported": "plugins.editProcess" }));
    }
    assert_eq!(harness.stored().await, before);
}
