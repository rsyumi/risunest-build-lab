use super::commands::{self, Preview, PreviewRequest};
use super::{memory_http::OPENAI_MEMORY_LOOPBACK, ollama_transport_tests::generation::loopback::{respond, serve, End}};
use crate::persistent_store::{commands::with_store, PersistentStore, PersistentStoreState, StoreError};
use serde_json::{json, Value};
use tauri::{test::MockRuntime, AppHandle, Manager};

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json");

// Fields drop in order: the app and its store close before the directory is removed.
pub(super) struct Harness { app: crate::test_app::MockApp, _directory: tempfile::TempDir }

/// Everything a preview could write: the revision, the stored records, every device setting (the generation journal
/// among them), the device embedding rows and the listed generations.
#[derive(Debug, PartialEq)]
pub(super) struct Stored {
    revision: i64, root: Value, preset: Value, character: Value, conversation: Value,
    device_revision: i64, settings: Vec<(String, rusqlite::types::Value)>, embeddings: Vec<Vec<rusqlite::types::Value>>,
}

pub(super) fn setup(root: &Value, preset: &Value, character: &Value) -> Harness {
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
    /// The preview holds only the last message and reads the others from the store.
    fn page_history(&self) {
        crate::persistent_store::commands::with_store_mut(self.app.state::<PersistentStoreState>(), |store| {
            store.history_paging = crate::persistent_store::generation::HistoryPaging { complete: 0, tail: 1 };
            Ok(())
        }).unwrap();
    }
    pub(super) fn handle(&self) -> AppHandle<MockRuntime> { self.app.handle().clone() }
    pub(super) fn request(&self, kind: &str, host: Option<Value>) -> PreviewRequest {
        self.preview_request(kind, host, None)
    }
    fn preview_request(&self, kind: &str, host: Option<Value>, operation: Option<&str>) -> PreviewRequest {
        self.preview_intent(kind, host, operation, json!({"kind":"ordinary"}))
    }
    fn preview_intent(&self, kind: &str, host: Option<Value>, operation: Option<&str>, intent: Value) -> PreviewRequest {
        let state = self.app.state::<PersistentStoreState>();
        let (revision, library, authority) = with_store(state, |store| Ok((store.revision()?, store.library_identity()?, store.lww_binding_authority()?))).unwrap();
        let mut request = json!({ "characterId": "character", "conversationId": "conversation", "expectedRevision": revision,
            "libraryIdentity": library, "bindingAuthority": authority, "effectivePresetId": "preset-a", "intent": intent, "kind": kind });
        if let Some(host) = host { request["host"] = host; }
        if let Some(operation) = operation { request["operation"] = json!(operation); }
        serde_json::from_value(request).unwrap()
    }
    pub(super) async fn stored(&self) -> Stored {
        assert!(commands::active(self.handle()).await.unwrap().is_empty(), "a preview listed a generation");
        let state = self.app.state::<PersistentStoreState>();
        with_store(state, |store| {
            let settings = {
                let connection = store.device_store().unwrap().connection();
                let mut statement = connection.prepare("SELECT key, value FROM device_settings ORDER BY key").unwrap();
                let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
                rows.collect::<Result<Vec<_>, _>>().unwrap()
            };
            let embeddings = {
                let mut statement = store.device_store()?.connection().prepare("SELECT * FROM hypa_embeddings ORDER BY cache_key").unwrap();
                let columns = statement.column_count();
                let rows = statement.query_map([], |row| (0..columns).map(|column| row.get(column)).collect::<rusqlite::Result<Vec<_>>>()).unwrap();
                rows.collect::<Result<Vec<_>, _>>().unwrap()
            };
            Ok(Stored {
                device_revision: store.device_store()?.revision()?,
                embeddings,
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

fn seed_documents(harness: &Harness, texts: &Value, vectors: &Value) {
    use crate::persistent_store::commands::hypa::native_cache::NativeCache;
    use risunest_ir::{Budget, OwnedVec, Text};
    use risunest_memory::hypa_v1::{CacheWrite, EmbeddingTarget, ImmediateCache};

    let budget = Budget::new(super::owner::OwnerLimits::production().compat, Default::default()).unwrap();
    let text = |value| Text::from_str(value, &budget).unwrap();
    let target = EmbeddingTarget::capture(&text("MiniLM"), None, &text(""), &text(""), &budget).unwrap();
    let mut entries = Vec::new();
    for (index, document) in texts.as_array().unwrap().iter().enumerate() {
        let key = target.cache_key(&text(document.as_str().unwrap()), &budget).unwrap();
        let mut bits = OwnedVec::new(&budget).unwrap();
        for component in vectors[index].as_array().unwrap() {
            bits.push((component.as_f64().unwrap() as f32).to_bits()).unwrap();
        }
        entries.push(CacheWrite { key: Some(key), bits });
    }
    assert!(NativeCache::for_app(harness.handle()).write_batch(&target, &entries, &budget).is_ok());
}

pub(super) fn embedding_answer(rows: &Value) -> Value {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let vectors = rows.as_array().unwrap();
    let bytes = vectors.iter().flat_map(|row| row.as_array().unwrap())
        .flat_map(|component| (component.as_f64().unwrap() as f32).to_le_bytes()).collect::<Vec<_>>();
    json!({"ok":true,"value":{"dimensions":vectors[0].as_array().unwrap().len(),"data":STANDARD.encode(bytes)}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ranked_memory_preview_reads_hits_without_storing_misses() {
    compare_ranked_preview("hypav3-remote-similarity-picks-middle", false).await;
    compare_ranked_preview("hypav3-experimental-local-ranked", true).await;
}

async fn compare_ranked_preview(id: &str, experimental: bool) {
    use super::host_port::HostExchange;
    use crate::native_script::input_host;

    let server = serve(|_, _| Vec::new()).await;
    let (mut root, steps, trace) = super::owner_tests::memory_send::preview_case(id, &server.origin);
    let character = root.as_object_mut().unwrap().remove("characters").unwrap();
    let preset = root.as_object_mut().unwrap().remove("botPresets").unwrap();
    root.as_object_mut().unwrap().remove("hypaCustomSettings");
    if !experimental { root["hypaModel"] = json!("MiniLM"); }
    let harness = setup(&root, &preset[0], &character[0]);
    let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,"localMiniLM":true});
    let before = harness.stored().await;
    let continuing = json!({"kind":"continue","usedContinueTokens":0});
    for request in [harness.request("prompt", Some(host.clone())), harness.preview_intent("body", Some(host.clone()), None, continuing.clone())] {
        let Preview::Failure { failure, .. } = commands::preview(harness.handle(), request).await.unwrap() else { panic!("no page answers the search") };
        assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()),
            ("memory", Some("[HypaV3] Similarity search failed: Error: Local embedding host is unavailable.")));
    }
    assert_eq!(harness.stored().await, before);

    // Replay the captured vectors on the page. Only the queries should reach it after the documents are seeded.
    let mut requests = trace.as_array().unwrap().iter().map(|entry|
        serde_json::from_str::<Value>(entry["body"].as_str().unwrap()).unwrap()).collect::<Vec<_>>();
    let primary = requests.pop().unwrap();
    let scenarios: &[&str] = if experimental { &["body"] } else { &["prompt", "body", "continue", "failure", "close"] };
    for &scenario in scenarios {
        if !experimental && scenario == "body" { seed_documents(&harness, &requests[0]["input"], &steps[0]["vectors"]); }
        let before = harness.stored().await;
        let operation = uuid::Uuid::new_v4().to_string();
        let consumer = uuid::Uuid::new_v4().to_string();
        let request = match scenario {
            "continue" => harness.preview_intent("body", Some(host.clone()), Some(&operation), continuing.clone()),
            "body" => harness.preview_request("body", Some(host.clone()), Some(&operation)),
            _ => harness.preview_request("prompt", Some(host.clone()), Some(&operation)),
        };
        let task = tokio::spawn(commands::preview(harness.handle(), request));
        let exchange = |holding, answer, end| input_host::exchange(commands::previews(), &operation, &consumer, true,
            holding, answer, Some(25_000), end);
        let mut next = exchange(None, None, None).await.unwrap();
        for (index, request) in requests.iter().enumerate().skip(usize::from(!experimental && scenario != "prompt")) {
            let HostExchange::Call { id, .. } = next else { panic!("expected MiniLM for {scenario}, got {next:?}") };
            let texts = if request["input"].is_array() { request["input"].clone() } else { json!([request["input"]]) };
            assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"embed","model":"MiniLM","texts":texts}));
            let answer = if scenario == "failure" { json!({"ok":false,"message":"Synthetic MiniLM query failure."}) }
                else { embedding_answer(&steps[index]["vectors"]) };
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
            if scenario == "close" {
                exchange(Some(id), None, Some(input_host::HostEnd::Close)).await.unwrap();
            }
            next = exchange(Some(id), Some(part), None).await.unwrap();
            if matches!(scenario, "failure" | "close") { break; }
        }
        assert!(matches!(next, HostExchange::Closed), "{scenario}: {next:?}");
        let result = tokio::time::timeout(std::time::Duration::from_secs(60), task).await.unwrap().unwrap();
        match (scenario, result) {
            ("prompt", Ok(Preview::Prompt { prompt, .. })) => {
                let messages: Value = serde_json::from_str(prompt.get()).unwrap();
                assert_eq!(messages[0]["content"], primary["messages"][0]["content"]);
            }
            // Ollama sends the same tail without a separate Continue instruction.
            ("body" | "continue", Ok(Preview::Body { body, .. })) => assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["body"], primary),
            ("failure", Ok(Preview::Failure { failure, .. })) => {
                assert_eq!(failure.category, "memory");
                assert_eq!(failure.sdk_message.as_deref(), Some("[HypaV3] Similarity search failed: Error: Synthetic MiniLM query failure."));
            }
            ("close", Err(StoreError::Validation { message })) => assert_eq!(message, "native-generation:preview-cancelled"),
            _ => panic!("unexpected preview outcome for {scenario}"),
        }
        assert_eq!(harness.stored().await, before, "preview changed stored data");
        assert!(server.requests().is_empty(), "preview dispatched a request");
    }
}

fn oracle() -> Value {
    use sha2::{Digest, Sha256};
    let oracle: Value = serde_json::from_slice(EXPECTED).unwrap();
    assert_eq!(oracle["fixtureSha256"], hex::encode(Sha256::digest(CASES)));
    oracle
}

// The first capture keeps the whole stored root; later ones keep what differs from it.
pub(super) fn records(first: &Value, result: &Value) -> (Value, Value, Value) {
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
        "openai-chat-bias", "reverse-proxy-bias-override",
        "ollama-request-module", "reverse-proxy-request-hooks",
    ]);
    let first = &cases[0]["result"];
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let hooks = result.get("hooks");
        let host = hooks.map(|_| hook_host(false, true, true)).or_else(|| result.get("host").cloned());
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
            Ok(Preview::Prompt { prompt, .. }) => prompt.get().to_owned(),
            Ok(Preview::Unsupported { unsupported }) => panic!("{id}: prompt preview refused as {unsupported}"),
            Ok(_) => panic!("{id}: prompt preview did not return a prompt"),
            Err(error) => panic!("{id}: prompt preview failed: {error:?}"),
        };
        assert_eq!(serde_json::from_str::<Value>(&prompt).unwrap(), result["prompt"], "{id}: prompt");
        assert_eq!(prompt, serde_json::to_string(&result["prompt"]).unwrap(), "{id}: prompt text");
        let preview = if let Some(hooks) = hooks {
            let mut replacement = Some(&hooks["replacement"]);
            hooked(&harness, "body", host.unwrap(), |call| {
                assert_eq!(call["kind"], "replacerBeforeRequest");
                assert_eq!(call["mode"], "model");
                assert_eq!(call["messages"], hooks["input"]);
                Some(json!({"ok":true,"value":replacement.take().expect("replayed request hook")}))
            }).await
        } else {
            OPENAI_MEMORY_LOOPBACK.scope(count_origin, commands::preview(harness.handle(), harness.request("body", host))).await
        };
        let body = match preview {
            Ok(Preview::Body { body, .. }) => body,
            Ok(Preview::Unsupported { unsupported }) => panic!("{id}: body preview refused as {unsupported}"),
            Ok(Preview::Failure { failure, .. }) => panic!("{id}: body preview failed: {:?} {:?}", failure.category, failure.field),
            Ok(_) => panic!("{id}: body preview did not return a body"),
            Err(error) => panic!("{id}: body preview failed: {error:?}"),
        };
        if let Some(hooks) = hooks {
            // The page owns the final afterRequest. Its input is the complete native Body.
            assert_eq!(body, hooks["provider"].as_str().unwrap(), "{id}: afterRequest input");
            assert_eq!(result["body"]["edited"], true);
        } else if let Some(escaped) = result["body"].as_str() {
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
        if id == "ollama-hosted" {
            // Saving prompt text on a reply must not change either preview or write a reply.
            let mut root = root;
            root["promptInfoInsideChat"] = json!(true);
            root["promptTextInfoInsideChat"] = json!(true);
            let enabled = setup(&root, &preset, &character);
            let initial = enabled.stored().await;
            let Preview::Prompt { prompt: actual, .. } = commands::preview(enabled.handle(), enabled.request("prompt", None)).await.unwrap()
                else { panic!("prompt text setting prevented the prompt preview") };
            assert_eq!(actual.get(), prompt);
            let Preview::Body { body: actual, .. } = commands::preview(enabled.handle(), enabled.request("body", None)).await.unwrap()
                else { panic!("prompt text setting prevented the body preview") };
            assert_eq!(actual, body);
            assert_eq!(enabled.stored().await, initial);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_request_body_preview_tokenizes_chat_bias() {
    let (mut root, mut preset, mut character) = case_records("openai-chat-bias");
    preset["bias"] = json!([]);
    character["bias"] = json!([["<|endoftext|>", -100]]);
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let preview = |kind| commands::preview(harness.handle(), harness.request(kind, None));
    assert!(matches!(preview("prompt").await, Ok(Preview::Prompt { .. })), "bias is outside the prompt");
    let Ok(Preview::Failure { failure, .. }) = preview("body").await else { panic!("expected a bias tokenizer failure") };
    assert_eq!((failure.category.as_str(), failure.field.as_deref()), ("tokenizer", Some("disallowed_special_token")));
    assert_eq!(harness.stored().await, before);

    let mut fallback = preset.clone();
    fallback["fallbackModels"] = json!({"model":["echo_model", preset["aiModel"]]});
    fallback["fallbackWhenBlankResponse"] = json!(true);
    for echo in ["Ready", " "] {
        let mut root = root.clone();
        root["echoDelay"] = json!(0);
        root["echoMessage"] = json!(echo);
        let harness = setup(&root, &fallback, &character);
        let before = harness.stored().await;
        match commands::preview(harness.handle(), harness.request("body", None)).await.unwrap() {
            Preview::Body { body, .. } if echo == "Ready" => assert_eq!(body, echo),
            Preview::Failure { failure, .. } if echo == " " => assert_eq!(failure.field.as_deref(), Some("disallowed_special_token")),
            _ => panic!("unexpected bias preview for echo {echo:?}"),
        }
        assert_eq!(harness.stored().await, before);
    }

    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    for accepted in [true, false] {
        let mut requested = false;
        let preview = hooked(&harness, "body", hook_host(false, true, true), |call| {
            assert_eq!(call["kind"], "replacerBeforeRequest");
            assert!(!requested, "failed bias conversion replayed the hook");
            requested = true;
            Some(if accepted { json!({"ok":true,"value":call["messages"]}) }
                else { json!({"ok":false,"message":"Synthetic callback failure"}) })
        }).await.unwrap();
        let Preview::Failure { failure, .. } = preview else { panic!("expected a failed Chat body preview") };
        if accepted {
            assert_eq!((failure.category.as_str(), failure.field.as_deref()), ("tokenizer", Some("disallowed_special_token")));
        } else {
            assert_eq!(failure.category, "plugin");
            assert_eq!(failure.sdk_message.as_deref(), Some("Synthetic callback failure"));
        }
        assert_eq!(harness.stored().await, before);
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
    let Ok(Preview::Body { body, .. }) = body else { panic!("expected an OpenRouter body preview") };
    let request: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(request["url"], "https://openrouter.ai/api/v1/chat/completions");
    assert_eq!(request["body"]["model"], "synthetic/first");
    assert_eq!(request["body"]["stream"], false);
    let Ok(Preview::Failure { failure, .. }) = preview("body").await else { panic!("expected a catalog failure") };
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
        let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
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
        let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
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
        let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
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
    for (model, image_setting) in [("gemini-2.5-flash", None), ("gemini-2.5-flash-image", Some(false)), ("gemini-2.5-flash", Some(true))] {
        let (mut root, mut preset, character) = case_records("gemini-flash");
        preset["aiModel"] = json!(format!("{model}-vertex"));
        if let Some(enabled) = image_setting {
            root["useStreaming"] = json!(true);
            preset["outputImageModal"] = json!(enabled);
        }
        root["google"]["projectId"] = json!("synthetic-preview");
        root["vertexRegion"] = json!("global");
        root["vertexAccessToken"] = json!("synthetic-preview-bearer");
        root["vertexAccessTokenExpires"] = json!(4_102_444_800_000_i64);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
            else { panic!("{model} {image_setting:?}: no Vertex body preview") };
        assert!(!body.contains("synthetic-preview-bearer"));
        let request: Value = serde_json::from_str(&body).unwrap();
        assert!(request["headers"]["Authorization"] == "Bearer [redacted]");
        if image_setting.is_some() {
            assert_eq!(request["body"]["generation_config"]["responseModalities"], json!(["TEXT","IMAGE"]), "{model}");
            assert!(request["url"] == format!("https://aiplatform.googleapis.com/v1/projects/synthetic-preview/locations/global/publishers/google/models/{model}:generateContent"));
        }
        assert!(harness.stored().await == before);
    }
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
        let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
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
        let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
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
            let Ok(Preview::Body { body, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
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

pub(super) fn case_records(id: &str) -> (Value, Value, Value) {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let case = cases.iter().find(|case| case["id"] == id).unwrap();
    records(&cases[0]["result"], &case["result"])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_minilm_previews_need_the_page_only_with_stored_hypa_memory() {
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
                    let Preview::Failure { failure, .. } = reply else { panic!("no page ranks the chunks: {kind}, selected={selected:?}") };
                    assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()),
                        ("memory", Some("Local embedding host is unavailable.")), "{kind}, selected={selected:?}");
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

/// The calls as they reach the page, which the page's own tests answer.
pub(super) fn page_calls() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/native-generation/previews/page-calls.json")).unwrap()
}

/// Every call a preview sends, by the fields that decide whether the page serves it. The page's tests read the same list.
pub(super) fn page_call_list() -> Vec<Value> {
    serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/native-generation/previews/page-call-list.json")).unwrap()
}

pub(super) fn listed_form(call: &Value) -> Value {
    let mut form = json!({"kind": call["kind"]});
    for key in ["action", "type", "deferred", "preparing", "mode"] {
        // A request before the preview can have any mode.
        if key == "mode" && call["preparing"] == true { continue; }
        if let Some(value) = call.get(key) { form[key] = value.clone(); }
    }
    form
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previews_answer_start_trigger_page_calls_without_native_writes() {
    let start = |effects: Value| json!([{"comment":"","type":"start","conditions":[],"effect":effects}]);
    let prompt = |name: &str| json!({"type":"v2SystemPrompt","location":"start","value":format!("Got {{{{getvar::{name}}}}}."),"valueType":"value","indent":0});
    let (mut root, mut preset, character) = case_records("ollama-hosted");
    let calls = page_calls();
    let reply = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Low tide."},
        {"inlineData":{"mimeType":"image/png","data":calls["drawn"]["data"]}}]}}]}).to_string();
    let server = serve(|_, _| (0..2).map(|_| respond("200 OK", &[("content-type", "application/json")],
        vec![reply.clone().into_bytes()], End::Finish)).collect()).await;
    root["customModels"] = json!([{"id":"xcustom:::drawing","internalId":"drawing","format":5,"url":format!("{}/drawing", server.origin),
        "key":"synthetic-drawing","flags":[1]}]);
    preset["subModel"] = json!("xcustom:::drawing");
    for (label, effects, answer, shown) in [
        ("avatar", json!([{"type":"triggerlua","code":r#"onStart = async(function(id) setChatVar(id, "pic", getCharacterImage(id)) end)"#}, prompt("pic")]),
            "{{inlayed::avatar}}", "Got {{inlayed::avatar}}."),
        ("image", json!([{"type":"v2ImgGen","value":"sky","valueType":"value","negValue":"clouds","negValueType":"value","outputVar":"pic","indent":0}, prompt("pic")]),
            "null", "Got null."),
        ("drawn", json!([{"type":"v2RunLLM","model":"submodel","value":"Draw.","valueType":"value","outputVar":"pic","indent":0}, prompt("pic")]),
            "", "Got Low tide."),
        ("input", json!([{"type":"v2GetAlertInput","display":"Where?","displayType":"value","outputVar":"place","indent":0}, prompt("place")]),
            "Harbor", "Got Harbor."),
        ("question", json!([{"type":"triggerlua","code":r#"onStart = async(function(id) setChatVar(id, "place", alertInput(id, "Where?"):await()) end)"#}, prompt("place")]),
            "Harbor", "Got Harbor."),
    ] {
        let mut character = character.clone();
        character["lowLevelAccess"] = json!(true);
        character["triggerscript"] = start(effects);
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        for kind in ["prompt", "body"] {
            let mut host = hook_host(false, false, false);
            host["pageCalls"] = json!(true);
            let mut served = 0;
            let preview = hooked(&harness, kind, host, |request| {
                let mut request = request.clone();
                // Native picks the key of a stored image.
                if label == "drawn" { request["key"] = json!("drawn"); }
                assert_eq!(request, calls[label], "{label} {kind}");
                served += 1;
                // The page answers a stored image without a value.
                Some(if label == "drawn" { json!({"ok":true}) } else { json!({"ok":true,"value":answer}) })
            }).await.unwrap();
            assert_eq!(served, 1, "{label} {kind}");
            let text = match preview {
                Preview::Prompt { prompt, .. } => prompt.get().to_owned(),
                Preview::Body { body, .. } => body,
                other => panic!("{label} {kind}: {}", serde_json::to_value(other).unwrap()),
            };
            assert!(text.contains(shown), "{label} {kind}: {text}");
        }
        assert_eq!(harness.stored().await, before, "{label}");
    }
    assert_eq!(server.requests().len(), 2, "each preview asks the image model once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trigger_search_previews_rank_cached_and_missing_documents_without_writes() {
    let server = serve(|_, _| Vec::new()).await;
    let (mut root, preset, mut character) = case_records("ollama-hosted");
    root["ollamaURL"] = json!(server.origin);
    root["hypaModel"] = json!("MiniLM");
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    character["lowLevelAccess"] = json!(true);
    let start = |effect: Value| json!({"comment":"","type":"start","conditions":[],"effect":[effect]});
    for effect in [
        json!({"type":"v2CheckSimilarity","source":"q","sourceType":"value","value":"far§near","valueType":"value","outputVar":"sim","indent":0}),
        json!({"type":"triggerlua","code":r#"onStart = async(function(id)
            local ranked = similarity(id, 'q', {'far', 'near'}):await()
            setChatVar(id, 'sim', table.concat(ranked, '§'))
        end)"#}),
    ] {
        let script = effect["type"].as_str().unwrap().to_owned();
        character["triggerscript"] = json!([start(effect), start(json!({"type":"v2SystemPrompt","location":"start",
            "value":"Ranked {{getvar::sim}}.","valueType":"value","indent":0}))]);
        let harness = setup(&root, &preset, &character);
        seed_documents(&harness, &json!(["near"]), &json!([[1, 0]]));
        let before = harness.stored().await;
        let mut host = hook_host(false, true, true);
        host["localMiniLM"] = json!(true);
        for kind in ["prompt", "body"] {
            // The same document must still be missing on the second preview. Only Body runs beforeRequest.
            let mut calls = [("far", [0, 1]), ("q", [1, 0])].into_iter();
            let mut replaced = false;
            let preview = hooked(&harness, kind, host.clone(), |call| {
                if let Some((text, vector)) = calls.next() {
                    assert_eq!(call["kind"], "embed", "{script} {kind}");
                    assert_eq!(call["model"], "MiniLM");
                    assert_eq!(call["texts"], json!([text]), "{script} {kind}");
                    return Some(embedding_answer(&json!([vector])));
                }
                assert!(kind == "body" && !replaced, "unexpected or repeated preview hook");
                assert_eq!(call["kind"], "replacerBeforeRequest");
                replaced = true;
                Some(json!({"ok":true,"value":call["messages"]}))
            }).await.unwrap();
            assert!(calls.next().is_none(), "{script} {kind} skipped a search");
            assert_eq!(replaced, kind == "body");
            let messages = match preview {
                Preview::Prompt { prompt, .. } if kind == "prompt" => serde_json::from_str::<Value>(prompt.get()).unwrap(),
                Preview::Body { body, .. } if kind == "body" => serde_json::from_str::<Value>(&body).unwrap()["body"]["messages"].clone(),
                _ => panic!("expected {kind} for {script}"),
            };
            assert!(messages.as_array().unwrap().iter().any(|message| message["content"] == "Ranked near§far."), "{script} {kind}: {messages}");
            assert_eq!(harness.stored().await, before, "{script} {kind} changed stored data");
        }
    }
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_text_previews_read_cached_documents_without_storing_misses() {
    let (mut root, preset, mut character) = case_records("ollama-hosted");
    character["name"] = json!("Mira");
    character["additionalText"] = json!("The lantern belongs to {{char}}.");
    let server = serve(|_, _| (0..4).map(|_| respond("200 OK", &[("content-type", "application/json")],
        vec![json!({"data":[{"embedding":[1.0]}]}).to_string().into_bytes()], End::Finish)).collect()).await;
    root["ollamaURL"] = json!(server.origin);
    root["hypaModel"] = json!("MiniLM");
    let local = setup(&root, &preset, &character);
    let before = local.stored().await;
    let Preview::Failure { failure, .. } = commands::preview(local.handle(), local.request("prompt", None)).await.unwrap()
        else { panic!("no page answers the search") };
    assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()), ("memory", Some("Local embedding host is unavailable.")));
    assert_eq!(local.stored().await, before);

    root["hypaModel"] = json!("custom");
    root["hypaCustomSettings"] = json!({"url":server.origin,"model":"example","key":""});
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let prompt = commands::preview(harness.handle(), harness.request("prompt", None)).await.unwrap();
    let Preview::Prompt { prompt, .. } = prompt else { panic!("additional text prompt preview") };
    assert!(prompt.get().contains("The lantern belongs to Mira."));
    assert_eq!(harness.stored().await, before);
    let body = commands::preview(harness.handle(), harness.request("body", None)).await.unwrap();
    let Preview::Body { body, .. } = body else { panic!("additional text body preview") };
    assert!(body.contains("The lantern belongs to Mira."));
    let inputs = server.requests().iter().map(|request| {
        assert_eq!(request.path, "/embeddings");
        serde_json::from_slice::<Value>(&request.body).unwrap()["input"].clone()
    }).collect::<Vec<_>>();
    assert_eq!(inputs.len(), 4, "both previews must fetch the missing document and query");
    assert_eq!(inputs[0], json!(["The lantern belongs to {{char}}."]));
    assert!(inputs[1].is_string());
    assert_eq!(inputs[..2], inputs[2..]);
    assert_eq!(harness.stored().await, before);

    root["hypaModel"] = json!("");
    root.as_object_mut().unwrap().remove("hypaCustomSettings");
    let local = setup(&root, &preset, &character);
    seed_documents(&local, &inputs[0], &json!([[1.0]]));
    let before = local.stored().await;
    let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,"localMiniLM":true});
    let preview = hooked(&local, "prompt", host, |call| {
        assert_eq!(call, &json!({"kind":"embed","model":"MiniLM","texts":[inputs[1]],"finishOnStop":true}));
        Some(embedding_answer(&json!([[1.0]])))
    }).await.unwrap();
    let Preview::Prompt { prompt, .. } = preview else { panic!("cached additional text prompt preview") };
    assert!(prompt.get().contains("The lantern belongs to Mira."));
    assert_eq!(local.stored().await, before);
}

fn add_process_emotion(character: &mut Value) {
    character["emotionImages"] = json!([["happy", "assets/happy.png"]]);
    character["customscript"] = json!([{"type":"editprocess","in":"First question","out":"@@emo happy","flag":"","ableFlag":false}]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_previews_skip_display_listeners() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "ollama-hosted").unwrap()["result"];
    let (mut root, preset, mut character) = records(&cases[0]["result"], result);
    root["useStreaming"] = json!(true);
    add_process_emotion(&mut character);
    root["streamingDeferDisplayProcessing"] = json!(false);
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    character["triggerscript"] = json!([{ "comment": "", "type": "manual", "conditions": [], "effect": [{
        "type": "triggerlua", "code": "listenEdit('editDisplay', function(id, value) return 'display only' end)"
    }] }]);
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false,
        "plugins": { "settled": true, "editProcess": 0, "editOutput": 0, "replacerBeforeRequest": 0,
            "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 } });
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let preview = commands::preview(harness.handle(), harness.request("prompt", Some(host.clone()))).await.unwrap();
    assert_eq!(serde_json::to_value(&preview).unwrap()["processEmotions"], json!(["happy"]));
    let prompt = match preview {
        Preview::Prompt { prompt, .. } => prompt,
        Preview::Unsupported { unsupported } => panic!("streaming prompt preview refused as {unsupported}"),
        _ => panic!("expected a streaming prompt preview"),
    };
    assert_eq!(serde_json::from_str::<Value>(prompt.get()).unwrap(), result["prompt"]);
    let preview = commands::preview(harness.handle(), harness.request("body", Some(host))).await.unwrap();
    assert_eq!(serde_json::to_value(&preview).unwrap()["processEmotions"], json!(["happy"]));
    let body = match preview {
        Preview::Body { body, .. } => body,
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
    let Ok(Preview::Failure { failure, .. }) = commands::preview(harness.handle(), harness.request("body", None)).await
        else { panic!("invalid schema should produce a request diagnostic") };
    assert_eq!(failure.category, "type");
    assert_eq!(failure.stage.as_deref(), Some("request"));
    assert_eq!(failure.field.as_deref(), Some("json-schema"));
    assert!(failure.sdk_message.is_some_and(|message| !message.is_empty()));
    assert_eq!(harness.stored().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_preview_resolves_schema_only_for_the_selected_fallback() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "openai-schema").unwrap()["result"];
    let (mut root, mut preset, character) = records(&cases[0]["result"], result);
    root["echoDelay"] = json!(0);
    preset["fallbackModels"] = json!({"model":["echo_model", preset["aiModel"]]});
    preset["fallbackWhenBlankResponse"] = json!(true);
    for (echo, invalid) in [(" ", false), ("Ready", true), (" ", true)] {
        root["echoMessage"] = json!(echo);
        if invalid { preset["jsonSchema"] = json!("{"); }
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        let preview = commands::preview(harness.handle(), harness.request("body", None)).await.unwrap();
        match preview {
            Preview::Body { body, .. } if !invalid => {
                let request: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(request["body"]["response_format"], result["body"]["body"]["response_format"]);
            }
            Preview::Body { body, .. } if echo == "Ready" => assert_eq!(body, echo),
            Preview::Failure { failure, .. } if invalid && echo == " " => assert_eq!(failure.field.as_deref(), Some("json-schema")),
            _ => panic!("unexpected preview for echo {echo:?}, invalid schema {invalid}"),
        }
        assert_eq!(harness.stored().await, before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_triggers_edit_only_the_body_preview_without_writes() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "ollama-hosted").unwrap()["result"];
    let start = json!({"type":"start","comment":"","conditions":[],"effect":[
        {"type":"v2SetVar","operator":"=","var":"bridge","value":"only","valueType":"value","indent":0},
        {"type":"modifychat","index":"0","value":"Changed question."}
    ]});
    let request = json!({"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Request {{getvar::bridge}}.","valueType":"value","indent":0}
    ]});
    let changed = |value: &Value| serde_json::from_str::<Value>(&value.to_string().replace("First question.", "Changed question.")).unwrap();
    let mut expected = changed(&result["body"]);
    expected["body"]["messages"][0]["content"] = json!("Request only.");
    for (source, paged) in [("triggers", false), ("triggers", true), ("modules", false), ("modules", true)] {
        let (mut root, preset, mut character) = records(&cases[0]["result"], result);
        character["chats"][0]["scriptstate"]["$bridge"] = json!("stored");
        character["chats"][0]["message"][1]["generationInfo"] = json!({"model":"Synthetic model"});
        if source == "modules" {
            root["enabledModules"] = json!(["active"]);
            root["modules"] = json!([{"id":"active","trigger":[request]}]);
            character["triggerscript"] = json!([start]);
        } else {
            character["triggerscript"] = json!([start,request]);
        }
        let harness = setup(&root, &preset, &character);
        if paged { harness.page_history(); }
        let before = harness.stored().await;
        let preview = commands::preview(harness.handle(), harness.request("prompt", result.get("host").cloned())).await.unwrap();
        let Preview::Prompt { prompt, .. } = preview else { panic!("expected original prompt for {source}") };
        assert_eq!(serde_json::from_str::<Value>(prompt.get()).unwrap(), changed(&result["prompt"]), "{source}");
        let body = commands::preview(harness.handle(), harness.request("body", result.get("host").cloned())).await.unwrap();
        let Preview::Body { body, .. } = body else { panic!("expected edited body for {source}") };
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected, "{source}");
        assert_eq!(harness.stored().await, before, "{source}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editprocess_inject_preview_uses_edited_history_without_storing_it() {
    let (root, preset, mut character) = case_records("ollama-hosted");
    character["customscript"] = json!([
        {"type":"editprocess","in":"First question","out":"STORED:question"},
        {"type":"editprocess","in":"STORED:","out":"@@inject"},
        {"type":"editprocess","in":"First answer.*","out":"seen={{previoususerchat}}"}
    ]);
    for paged in [false, true] {
        let harness = setup(&root, &preset, &character);
        if paged { harness.page_history(); }
        let before = harness.stored().await;
        let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false});
        let Preview::Prompt { prompt, .. } = commands::preview(harness.handle(), harness.request("prompt", Some(host))).await.unwrap()
            else { panic!("expected an inject prompt preview") };
        let prompt: Value = serde_json::from_str(prompt.get()).unwrap();
        let rows = prompt.as_array().unwrap();
        let content = |id: &str| &rows.iter().find(|row| row["memo"] == id).unwrap()["content"];
        assert_eq!(content("message-a"), "question.", "paged {paged}");
        assert_eq!(content("message-b"), "seen=STORED:question.", "paged {paged}");
        assert_eq!(harness.stored().await, before, "paged {paged}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_too_large_for_the_page_is_refused_and_stores_nothing() {
    let (root, preset, character) = case_records("openai-compatible-reverse-proxy");
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    for kind in ["prompt", "body"] {
        let refused = commands::preview_limited(harness.handle(), harness.request(kind, None), 64).await.unwrap();
        assert!(matches!(refused, Preview::Unsupported { unsupported } if unsupported == "preview-limit"), "{kind}");
        assert!(matches!(commands::preview_limited(harness.handle(), harness.request(kind, None), 1 << 20).await,
            Ok(Preview::Prompt { .. } | Preview::Body { .. })), "{kind}");
    }
    assert_eq!(harness.stored().await, before);
}

fn hook_setup(id: &str, after_only: bool) -> Harness {
    let (mut root, mut preset, mut character) = case_records(id);
    if id == "openai-schema" {
        preset["jsonSchema"] = json!("export interface Reply {\n  {{getvar::bridge}}: string;\n}");
        character["chats"][0]["scriptstate"]["$bridge"] = json!("draft");
        character["triggerscript"] = json!([{"type":"request","comment":"","conditions":[],"effect":[
            {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Request {{getvar::bridge}}.","valueType":"value","indent":0}
        ]}]);
        if after_only {
            root["echoDelay"] = json!(0);
            root["echoMessage"] = json!(" ");
            preset["fallbackModels"] = json!({"model":["echo_model", preset["aiModel"]]});
            preset["fallbackWhenBlankResponse"] = json!(true);
        }
    }
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    if id == "ollama-hosted" { root["useStreaming"] = json!(true); }
    if id == "openai-direct-escape-stream" { root["openAIKey"] = json!(""); }
    setup(&root, &preset, &character)
}

pub(super) fn hook_host(process: bool, before: bool, after: bool) -> Value {
    json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false,
        "plugins": { "settled": true, "editProcess": u32::from(process), "editOutput": 0,
            "replacerBeforeRequest": u32::from(before), "replacerAfterRequest": u32::from(after),
            "chatOutput": 0, "bodyIntercepters": 0 } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_hooks_of_the_page_need_no_native_call_for_the_body_or_the_prompt() {
    let harness = hook_setup("ollama-hosted", false);
    let before = harness.stored().await;
    let after = commands::preview(harness.handle(), harness.request("body", Some(hook_host(false, false, true)))).await.unwrap();
    let Preview::Body { body, .. } = after else { panic!("the page runs afterRequest hooks on the returned body") };
    let actual: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(actual["stream"], true);
    assert_eq!(actual["body"]["stream"], true);
    // The prompt is the machine's list before request replacers, as TS shows it.
    let host = hook_host(false, true, false);
    assert!(matches!(commands::preview(harness.handle(), harness.request("prompt", Some(host))).await, Ok(Preview::Prompt { .. })));
    assert_eq!(harness.stored().await, before);
}

// Serve the same operation-specific exchanges as the page. None simulates losing the document mid-call.
pub(super) async fn hooked(harness: &Harness, kind: &str, host: Value, mut reply: impl FnMut(&Value) -> Option<Value>) -> Result<Preview, StoreError> {
    use super::host_port::HostExchange;
    use crate::native_script::input_host::{self, HostEnd};
    let operation = uuid::Uuid::new_v4().to_string();
    let consumer = uuid::Uuid::new_v4().to_string();
    let request = harness.preview_request(kind, Some(host), Some(&operation));
    let task = tokio::spawn(commands::preview(harness.handle(), request));
    let exchange = |holding, answer, end| input_host::exchange(commands::previews(), &operation, &consumer, true,
        holding, answer, Some(25_000), end);
    let beside = |id, part: Value| input_host::exchange(commands::previews(), &operation, &consumer, false,
        Some(id), Some(serde_json::from_value(part).unwrap()), Some(0), None);
    let mut next = exchange(None, None, None).await.unwrap();
    assert!(matches!(next, HostExchange::Call { .. }), "expected preview hook");
    while let HostExchange::Call { id, .. } = next {
        let call = serde_json::to_value(&next).unwrap()["call"].take();
        assert!(page_call_list().contains(&listed_form(&call)), "the list of preview calls lacks {}", listed_form(&call));
        let Some(answer) = reply(&call) else {
            exchange(Some(id), None, Some(HostEnd::Close)).await.unwrap();
            break;
        };
        // An array holds the units of a provider's stream.
        let mut units = match answer { Value::Array(units) => units, answer => vec![answer] };
        let part = json!({"id":id,"index":units.len() - 1,"last":true,"text":units.pop().unwrap().to_string()});
        for (index, unit) in units.iter().enumerate() {
            let chunk = json!({"id":id,"index":index,"last":true,"chunk":true,"text":unit.to_string()});
            let more = exchange(Some(id), Some(serde_json::from_value(chunk).unwrap()), None).await.unwrap();
            assert!(matches!(more, HostExchange::More));
        }
        next = if call["deferred"] == true {
            // The page acknowledges a Lua question first and answers it beside the next request.
            for part in [json!({"id":id,"opened":true,"index":0,"last":true,"text":""}), part] {
                assert!(matches!(beside(id, part).await.unwrap(), HostExchange::Idle));
            }
            exchange(None, None, None).await.unwrap()
        } else { exchange(Some(id), Some(serde_json::from_value(part).unwrap()), None).await.unwrap() };
        assert!(matches!(next, HostExchange::Call { .. } | HostExchange::Closed), "preview exchange stalled");
    }
    tokio::time::timeout(std::time::Duration::from_secs(60), task).await.expect("preview did not finish").unwrap()
}

fn save_bridge(harness: &Harness, stored: &mut Stored) {
    use crate::persistent_store::{commands::with_store_mut, lww, WorkingSetCommit};
    use risunest_sync_wire::unit::UnitKey;
    stored.conversation["scriptstate"]["$bridge"] = json!("reply");
    stored.revision = with_store_mut(harness.app.state(), |store| store.commit(&WorkingSetCommit {
        expected_revision: stored.revision,
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(),
            value: stored.conversation["scriptstate"].clone(),
        }]),
        ..Default::default()
    })).unwrap().revision;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_preview_uses_buffered_summary_plugins_without_dispatch_or_writes() {
    let corpus: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let base = &corpus["base"];
    let entry = corpus["cases"].as_array().unwrap().iter().find(|case| case["id"] == "pp3-supa-provider").unwrap();
    let server = serve(|_, _| Vec::new()).await;
    let mut root = base["root"].clone();
    root["ollamaURL"] = json!(server.origin);
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    let mut preset = base["preset"].clone();
    preset.as_object_mut().unwrap().extend(entry["preset"].as_object().unwrap().clone());
    let mut character = base["character"].clone();
    character["chats"] = json!([base["conversation"]]);
    character["chats"][0]["message"] = base["messages"].clone();
    let harness = setup(&root, &preset, &character);
    let before = harness.stored().await;
    let mut host = hook_host(false, false, false);
    host["plugins"] = json!(super::aux_request::tests::plugin_capture("provider"));
    let mut order = ["replacerBeforeRequest", "provider", "replacerAfterRequest"].into_iter();
    let preview = hooked(&harness, "prompt", host, |call| {
        assert_eq!(call["preparing"], true);
        let kind = order.next().expect("unexpected primary hook or repeated summary");
        assert_eq!(call["kind"], kind);
        let value = match kind {
            "replacerBeforeRequest" => {
                assert_eq!(call["mode"], "memory");
                let mut messages = call["messages"].clone();
                assert!(messages[0]["content"].as_str().unwrap().contains("Turn 1."));
                messages[0]["content"] = json!("Edited summary request");
                messages
            }
            "provider" => {
                assert_eq!(call["name"], "synthetic");
                assert_eq!(call["argument"]["mode"], "memory");
                assert_eq!(call["argument"]["prompt_chat"][0]["content"], "Edited summary request");
                json!({"kind":"success","value":"Buffered summary"})
            }
            "replacerAfterRequest" => {
                assert_eq!(call["mode"], "memory");
                assert_eq!(call["text"], "Buffered summary");
                json!("Edited summary")
            }
            _ => unreachable!(),
        };
        Some(json!({"ok":true,"value":value}))
    }).await.unwrap();
    assert!(order.next().is_none());
    let Preview::Prompt { prompt, .. } = preview else { panic!("expected prompt with plugin summary") };
    let messages: Value = serde_json::from_str(prompt.get()).unwrap();
    assert_eq!(messages[0]["content"], "<Previous Conversation>Edited summary</Previous Conversation>");
    assert!(server.requests().is_empty());
    assert_eq!(harness.stored().await, before);

    // A summary provider can save directly even when there is no main request replacer.
    let (_, schema, _) = case_records("openai-schema");
    preset["fallbackModels"]["model"] = json!([schema["aiModel"]]);
    preset["jsonSchemaEnabled"] = json!(true);
    preset["jsonSchema"] = json!("export interface Reply {\n  {{getvar::bridge}}: string;\n}");
    character["chats"][0]["scriptstate"]["$bridge"] = json!("draft");
    let harness = setup(&root, &preset, &character);
    let mut stored = harness.stored().await;
    let mut host = hook_host(false, false, false);
    host["plugins"]["auxProviders"] = json!(super::aux_request::tests::plugin_capture("provider").aux_providers);
    let preview = hooked(&harness, "body", host, |call| {
        assert_eq!(call["kind"], "provider");
        assert_eq!(call["argument"]["mode"], "memory");
        save_bridge(&harness, &mut stored);
        Some(json!({"ok":true,"value":{"kind":"success","value":"Buffered summary"}}))
    }).await.unwrap();
    let Preview::Body { body, .. } = preview else { panic!("expected body with plugin summary") };
    let request: Value = serde_json::from_str(&body).unwrap();
    let schema = &request["body"]["response_format"]["json_schema"]["schema"];
    assert_eq!(schema["properties"], json!({"reply":{"type":"string"}}));
    assert!(server.requests().is_empty());
    assert_eq!(harness.stored().await, stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_hooks_transform_prompt_and_body_in_order() {
    let oracle = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    for (id, kind, after_only) in [
        ("ollama-hosted-escape-stream", "prompt", false),
        ("ollama-hosted-escape-stream", "body", false),
        ("openai-direct-escape-stream", "body", false),
        ("openai-chat-bias", "body", false),
        ("openai-schema", "body", false),
        ("openai-schema", "body", true),
        ("openai-legacy-instruct", "body", false),
        ("echo", "body", false),
    ] {
        let result = &cases.iter().find(|case| case["id"] == id).unwrap()["result"];
        let harness = hook_setup(id, after_only);
        let mut stored = harness.stored().await;
        let mut edited = false;
        let mut requested = false;
        // The page applies afterRequest to the final body. Only intermediate bodies need a previewBody call.
        let preview = hooked(&harness, kind, hook_host(!after_only, !after_only, true), |call| {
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
                    if id == "openai-schema" { save_bridge(&harness, &mut stored); }
                    Some(json!({"ok":true,"value":messages}))
                }
                "previewBody" if after_only => {
                    assert_eq!(call["body"], " ");
                    save_bridge(&harness, &mut stored);
                    Some(json!({"ok":true,"value":true}))
                }
                _ => panic!("unexpected preview hook"),
            }
        }).await.unwrap();
        match preview {
            Preview::Prompt { prompt, .. } if kind == "prompt" => {
                let mut expected = result["prompt"].clone();
                let question = expected.as_array_mut().unwrap().iter_mut().find(|message| message["memo"] == "message-a").unwrap();
                question["content"] = json!("Processed.");
                assert_eq!(serde_json::from_str::<Value>(prompt.get()).unwrap(), expected);
            }
            Preview::Body { body, .. } if kind == "body" => {
                assert_eq!(requested, !after_only, "beforeRequest runs even for a fixed preview");
                let replacement = "Replaced \u{e9b8}once\u{e9b9}.";
                if id == "openai-direct-escape-stream" {
                    assert!(body.contains(replacement), "compatible preview uses replaced messages");
                } else if id == "openai-schema" {
                    let request: Value = serde_json::from_str(&body).unwrap();
                    let schema = &request["body"]["response_format"]["json_schema"]["schema"];
                    assert_eq!(schema["properties"], json!({"reply":{"type":"string"}}), "after_only={after_only}");
                    assert_eq!(request["body"]["messages"][0]["content"], "Request reply.", "after_only={after_only}");
                } else if id == "openai-chat-bias" {
                    let expected = result["body"].to_string().replace("First question.", "Replaced {once}.");
                    assert_eq!(body, expected, "beforeRequest changes the messages and preserves Chat bias");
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
async fn blank_echo_preview_advances_only_with_an_enabled_next_model_and_preserves_bias() {
    let (mut root, mut preset, mut character) = case_records("echo");
    let blank = "\u{feff}\t ";
    root["echoMessage"] = json!(blank);
    root["echoDelay"] = json!(0);
    root["novellistAPI"] = json!("synthetic-novellist-key");
    preset["bias"] = json!([["rain\\nfall",-2]]);
    character["bias"] = json!([["晴れ",3]]);
    for (enabled, next) in [(false, "novellist"), (true, ""), (true, "novellist")] {
        preset["fallbackModels"] = json!({"model":["", "", next]});
        preset["fallbackWhenBlankResponse"] = json!(enabled);
        let harness = setup(&root, &preset, &character);
        let stored = harness.stored().await;
        let Preview::Body { body, .. } = commands::preview(harness.handle(), harness.request("body", None)).await.unwrap()
            else { panic!("expected a successful Body preview") };
        if enabled && !next.is_empty() {
            let request: Value = serde_json::from_str(&body).expect("BOM whitespace should advance to NovelList");
            assert_eq!(request["body"]["model"], "supertrin");
            assert_eq!(request["body"]["logit_bias"], "rain\nfall<<|>>晴れ");
            assert_eq!(request["body"]["logit_bias_values"], "-2|3");
        } else {
            assert_eq!(body, blank);
        }
        assert_eq!(harness.stored().await, stored);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_preview_keys_the_prompt_cache_with_its_chat() {
    let (mut root, mut preset, character) = case_records("echo");
    root["echoMessage"] = json!("\u{feff}\t ");
    root["echoDelay"] = json!(0);
    preset["promptTemplate"] = json!([{"type":"chat","rangeStart":0,"rangeEnd":"end"},{"type":"cache","name":"","depth":1,"role":"all"}]);
    preset["fallbackWhenBlankResponse"] = json!(true);
    for (model, fallbacks) in [("gpt-5.6", json!([])), ("echo_model", json!(["", "gpt-5.6-sol-response-api"]))] {
        preset["aiModel"] = json!(model);
        preset["fallbackModels"] = json!({"model":fallbacks});
        let harness = setup(&root, &preset, &character);
        let Preview::Body { body, .. } = commands::preview(harness.handle(), harness.request("body", None)).await.unwrap()
            else { panic!("{model}: expected a request body") };
        let request: Value = serde_json::from_str(&body).unwrap_or_else(|error| panic!("{model}: {error}"));
        assert_eq!(request["body"]["prompt_cache_key"], "conversation", "{model}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edited_body_preview_keeps_the_page_result_or_restarts_from_the_prepared_prompt() {
    let (mut root, mut preset, mut character) = case_records("ollama-hosted");
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    root["echoMessage"] = json!("First body.");
    root["echoDelay"] = json!(0);
    preset["fallbackModels"] = json!({"model":["echo_model", "", "ollama-hosted"]});
    preset["fallbackWhenBlankResponse"] = json!(true);
    character["triggerscript"] = json!([{"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2GetRequestState","index":"0","indexType":"value","outputVar":"start","indent":0},
        {"type":"v2ConcatString","source1":"start","source1Type":"var","source2":" [request]","source2Type":"value","outputVar":"line","indent":0},
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"line","valueType":"var","indent":0}
    ]}]);
    add_process_emotion(&mut character);
    let harness = setup(&root, &preset, &character);
    let stored = harness.stored().await;
    // A nonterminal result must pass the byte limit before the page can inspect it.
    let operation = uuid::Uuid::new_v4().to_string();
    let consumer = uuid::Uuid::new_v4().to_string();
    let request = harness.preview_request("body", Some(hook_host(false, false, true)), Some(&operation));
    let result = tokio::select! { biased;
        result = commands::preview_limited(harness.handle(), request, "First body.".len() - 1) => result,
        Ok(super::host_port::HostExchange::Call { .. }) = crate::native_script::input_host::exchange(
            commands::previews(), &operation, &consumer, true, None, None, Some(25_000), None,
        ) => panic!("oversize body reached the page"),
    };
    assert!(matches!(result, Ok(Preview::Unsupported { unsupported }) if unsupported == "preview-limit"));
    assert_eq!(harness.stored().await, stored);

    for blank in [false, true] {
        let mut first_edited = false;
        let mut offered = false;
        let preview = hooked(&harness, "body", hook_host(false, true, true), |call| {
            match call["kind"].as_str().unwrap() {
                "replacerBeforeRequest" => {
                    let mut messages = call["messages"].clone();
                    assert!(!messages[0]["content"].as_str().unwrap().contains("[request]"), "request trigger leaked across models");
                    let question = messages.as_array_mut().unwrap().iter_mut()
                        .find(|row| row["content"] == "First question.").expect("each target receives the original prompt");
                    question["content"] = json!(if offered { "Second edit." } else {
                        first_edited = true;
                        "First edit."
                    });
                    Some(json!({"ok":true,"value":messages}))
                }
                "previewBody" => {
                    assert!(first_edited, "the first request hook must run before the body is offered");
                    assert!(!offered, "the last body belongs to the ordinary page hook");
                    offered = true;
                    assert_eq!(call["body"], "First body.");
                    assert_eq!(call["processEmotions"], json!(["happy"]));
                    Some(json!({"ok":true,"value":blank}))
                }
                _ => panic!("unexpected preview hook"),
            }
        }).await.unwrap();
        assert!(offered);
        if blank {
            let Preview::Body { body, process_emotions, .. } = preview else { panic!("expected the fallback body") };
            assert!(body.contains("Second edit.") && !body.contains("First edit."));
            assert_eq!(body.matches("[request]").count(), 1, "fallback request edit");
            assert!(process_emotions.is_empty());
        } else {
            assert_eq!(serde_json::to_value(preview).unwrap(), json!({"bodyHandled":true}));
        }
        assert_eq!(harness.stored().await, stored);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_request_edit_preserves_the_complete_plugin_array() {
    let (mut root, preset, mut character) = case_records("ollama-hosted");
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    character["triggerscript"] = json!([{"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Partial edit.","valueType":"value","indent":0},
        {"type":"v2SetRequestState","index":"1","indexType":"value","value":"Missing row.","valueType":"value","indent":0}
    ]}]);
    let harness = setup(&root, &preset, &character);
    let stored = harness.stored().await;
    let replacement = json!([{"role":"user","content":"Shortened by plugin."}]);
    let preview = hooked(&harness, "body", hook_host(false, true, false), |call| {
        assert_eq!(call["kind"], "replacerBeforeRequest");
        Some(json!({"ok":true,"value":replacement}))
    }).await.unwrap();
    let Preview::Body { body, .. } = preview else { panic!("expected plugin body") };
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["body"]["messages"], replacement);
    assert_eq!(harness.stored().await, stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn echo_rejects_system_only_body() {
    let (mut root, mut preset, mut character) = case_records("echo");
    add_process_emotion(&mut character);
    root["plugins"] = json!([{ "name": "synthetic", "enabled": true, "version": "3.0" }]);
    preset["enableCustomFlags"] = json!(true);
    preset["customFlags"] = json!([7]);
    let harness = setup(&root, &preset, &character);
    let stored = harness.stored().await;
    let preview = hooked(&harness, "body", hook_host(false, true, false), |call| {
        assert_eq!(call["kind"], "replacerBeforeRequest");
        Some(json!({"ok":true,"value":[{"role":"system","content":"Synthetic instruction."}]}))
    }).await.unwrap();
    assert_eq!(serde_json::to_value(&preview).unwrap()["processEmotions"], json!(["happy"]));
    let Preview::Failure { failure, .. } = preview else { panic!("Echo Body accepted system-only messages") };
    assert!(failure.sdk_message.as_deref().unwrap().contains("role"));
    assert_eq!(harness.stored().await, stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_hooks_fail_without_replay() {
    let harness = hook_setup("ollama-hosted", false);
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
        if lost {
            assert!(matches!(preview, Err(StoreError::Validation { message }) if message == "native-generation:preview-cancelled"));
        } else {
            let Ok(Preview::Failure { failure, .. }) = preview else { panic!("failed preview must not fall back") };
            assert_eq!(failure.category, "plugin");
            assert_eq!(failure.sdk_message.as_deref(), Some("Synthetic callback failure"));
        }
        assert_eq!(harness.stored().await, stored);
    }
}
