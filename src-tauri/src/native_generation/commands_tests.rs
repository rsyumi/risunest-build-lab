use super::{
    commands::{self, NormalizationInput, Reservation, RouteDispatch, RouteOutput, RouteStatus},
    ollama_decode::Cancellation,
    operation::{Phase, Ticket},
    owner,
    preparation_owner::tests::{gate_service_step, GateRegistration},
    service,
};
use crate::persistent_store::{
    commands::{with_store, with_store_mut},
    generation::CancelReason,
    PersistentStore, PersistentStoreState, StoreResult,
};
use loopback::serve;
use risunest_sync_wire::unit::UnitKey;
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::Duration};
use tauri::{test::MockRuntime, AppHandle, Manager};

const USER_AGENT: &str = "Mozilla/5.0 (Synthetic) RisuNest-command-test";

#[path = "trigger_similarity_tests.rs"]
mod trigger_similarity;

#[path = "plugin_provider_tests.rs"]
mod plugin_provider;

mod loopback {
    use std::{sync::{Arc, Mutex}, time::Duration};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}, sync::watch, task::JoinHandle};

    enum Release { Hold, All, Except(usize), Through(usize) }

    struct Shared {
        status: &'static str,
        body: String,
        summary: Option<(Vec<u8>, String)>,
        requests: watch::Sender<usize>,
        dropped: watch::Sender<usize>,
        released: watch::Sender<Release>,
        user_agents: Mutex<Vec<String>>,
        bodies: Mutex<Vec<Vec<u8>>>,
    }

    pub struct Server { pub origin: String, shared: Arc<Shared>, task: JoinHandle<()> }

    impl Drop for Server { fn drop(&mut self) { self.task.abort(); } }

    // A guard against a hung owner, not a timing assertion.
    async fn reached(counter: &watch::Sender<usize>, count: usize) {
        let mut receiver = counter.subscribe();
        tokio::time::timeout(Duration::from_secs(30), receiver.wait_for(|value| *value >= count)).await
            .unwrap_or_else(|_| panic!("loopback condition was not reached (wanted {count}, observed {})", *counter.borrow())).unwrap();
    }

    impl Server {
        pub fn requests(&self) -> usize { *self.shared.requests.borrow() }
        pub fn dropped(&self) -> usize { *self.shared.dropped.borrow() }
        pub fn user_agents(&self) -> Vec<String> { self.shared.user_agents.lock().unwrap().clone() }
        pub fn bodies(&self) -> Vec<Vec<u8>> { self.shared.bodies.lock().unwrap().clone() }
        pub fn release(&self) { self.shared.released.send_replace(Release::All); }
        pub fn release_except(&self, index: usize) { self.shared.released.send_replace(Release::Except(index)); }
        pub fn release_through(&self, count: usize) { self.shared.released.send_replace(Release::Through(count)); }
        pub async fn requested(&self, count: usize) { reached(&self.shared.requests, count).await }
        pub async fn closed_by_client(&self, count: usize) { reached(&self.shared.dropped, count).await }
    }

    // A held reply waits for `release` or for the client to close the connection.
    pub async fn serve(status: &'static str, body: &str, hold: bool) -> Server {
        serve_replies(status, body, hold, None).await
    }

    pub async fn serve_replies(status: &'static str, body: &str, hold: bool, summary: Option<(Vec<u8>, String)>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let shared = Arc::new(Shared { status, body: body.to_owned(), summary, requests: watch::channel(0).0, dropped: watch::channel(0).0,
            released: watch::channel(if hold { Release::Hold } else { Release::All }).0,
            user_agents: Mutex::new(Vec::new()), bodies: Mutex::new(Vec::new()) });
        let accepted = shared.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await { tokio::spawn(handle(stream, accepted.clone())); }
        });
        Server { origin, shared, task }
    }

    async fn handle(mut stream: TcpStream, shared: Arc<Shared>) {
        let Some((agent, body)) = read_request(&mut stream).await else { return };
        let summary_reply = shared.summary.as_ref().filter(|(request, _)| request == &body).map(|(_, reply)| reply);
        shared.user_agents.lock().unwrap().push(agent);
        let index = {
            let mut bodies = shared.bodies.lock().unwrap();
            bodies.push(body);
            bodies.len() - 1
        };
        shared.requests.send_modify(|value| *value += 1);
        if summary_reply.is_none() {
            let mut released = shared.released.subscribe();
            let release = released.wait_for(|state| match state {
                Release::Hold => false,
                Release::All => true,
                Release::Except(held) => *held != index,
                Release::Through(count) => index < *count,
            });
            let mut probe = [0; 1];
            tokio::select! {
                _ = release => {}
                _ = stream.read(&mut probe) => { shared.dropped.send_modify(|value| *value += 1); return; }
            }
        }
        let reply = summary_reply.unwrap_or(&shared.body);
        let content_type = if reply.starts_with("data: ") { "text/event-stream" } else { "application/json" };
        let head = format!("HTTP/1.1 {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", shared.status, reply.len());
        if stream.write_all(head.as_bytes()).await.is_ok() && stream.write_all(reply.as_bytes()).await.is_ok() { let _ = stream.shutdown().await; }
    }

    async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
        let mut data = Vec::new();
        let mut block = [0; 4096];
        let head = loop {
            if let Some(index) = data.windows(4).position(|window| window == b"\r\n\r\n") { break index + 4; }
            let read = stream.read(&mut block).await.ok()?;
            if read == 0 { return None; }
            data.extend_from_slice(&block[..read]);
        };
        let text = std::str::from_utf8(&data[..head]).ok()?.to_owned();
        let header = |name: &str| text.split("\r\n").filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.trim().to_owned());
        let length = header("content-length").map_or(Some(0), |value| value.parse::<usize>().ok())?;
        while data.len() < head + length {
            let read = stream.read(&mut block).await.ok()?;
            if read == 0 { return None; }
            data.extend_from_slice(&block[..read]);
        }
        Some((header("user-agent").unwrap_or_default(), data[head..head + length].to_vec()))
    }
}

fn reply(content: Value) -> String {
    json!({ "model": "synthetic-model", "created_at": "2026-10-25T00:00:00Z", "message": { "role": "assistant", "content": content }, "done": true }).to_string()
}

#[tokio::test]
async fn auxiliary_requests_cancel_independently_and_use_the_named_revision() {
    let server = serve("200 OK", &reply(json!("Accepted  Synthetic character: stop here")), false).await;
    let harness = setup(&server.origin, json!({"subModel":"ollama-hosted"}), None);
    let revision = harness.revision();
    let call = |id: &str, revision: i64, current: bool| {
        let request = serde_json::from_value(json!({
            "requestId":id, "expectedRevision":revision, "mode":"submodel", "options":{"hasCurrentChar":current},
            "characterId":"character", "conversationId":"conversation", "effectivePresetId":"preset-a",
            "messages":[{"role":"user","content":"Suggest a reply."}],
            "host":{"timeZone":{"transitions":[[0,0]],"end":1000},"regexExcluded":false}
        })).unwrap();
        commands::auxiliary(harness.handle(), request)
    };
    let request_id = uuid::Uuid::new_v4().to_string();
    commands::native_generation_aux_cancel(request_id.clone()).await;
    let aborted = bounded(call(&request_id, revision, true)).await.unwrap();
    assert_eq!(json!(aborted), json!({"type":"fail","result":"Aborted"}));
    let stale = bounded(call("aux-stale", revision - 1, true)).await.unwrap();
    assert_eq!(json!(stale), json!({"unsupported":"requestBuild"}));
    let answer = bounded(call("aux-current", revision, true)).await.unwrap();
    assert_eq!(json!(answer), json!({"type":"success","result":"Accepted","model":"ollama-hosted"}));
    let without_character = bounded(call("aux-no-character", revision, false)).await.unwrap();
    assert_eq!(json!(without_character), json!({"type":"success","result":"Accepted  Synthetic character: stop here","model":"ollama-hosted"}));
    assert_eq!(server.requests(), 2);
    assert_eq!(harness.revision(), revision);
}

#[tokio::test]
async fn auxiliary_plugin_calls_end_with_their_request_and_renderer() {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("unexpected")), false).await;
    let harness = setup(&server.origin, json!({"subModel":"ollama-hosted"}), None);
    let request_id = uuid::Uuid::new_v4().to_string();
    let consumer = uuid::Uuid::new_v4().to_string();
    let mut host = page_host(false);
    host["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":1,
        "replacerAfterRequest":0,"bodyIntercepters":0,"chatOutput":0});
    let request = serde_json::from_value(json!({
        "requestId":request_id, "expectedRevision":harness.revision(), "mode":"submodel", "options":{},
        "characterId":"character", "conversationId":"conversation", "effectivePresetId":"preset-a",
        "messages":[{"role":"user","content":"Suggest a reply."}], "host":host
    })).unwrap();
    let exchange = |holding, answer, wait| commands::auxiliary_host_exchange(
        request_id.clone(), consumer.clone(), true, holding, answer, Some(wait));
    assert!(matches!(exchange(None, None, 0).await.unwrap(), HostExchange::Idle));
    let mut pending = Box::pin(commands::auxiliary(harness.handle(), request));
    let offered = bounded(async {
        loop {
            tokio::select! {
                _ = &mut pending => panic!("request ended before the plugin ran"),
                reply = exchange(None, None, 25_000) => match reply.unwrap() {
                    HostExchange::Idle => continue,
                    offer => break offer,
                }
            }
        }
    }).await;
    let HostExchange::Call { id, .. } = offered else { panic!("expected a before-request replacer: {offered:?}") };
    let call = &json!(offered)["call"];
    assert_eq!(call["kind"], "replacerBeforeRequest");
    assert_eq!(call["mode"], "submodel");
    harness.state().reset_renderer_session().unwrap();
    let aborted = bounded(pending).await.unwrap();
    assert_eq!(json!(aborted), json!({"type":"fail","result":"Aborted"}));
    let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
    assert!(matches!(exchange(Some(id), Some(answer), 0).await.unwrap(), HostExchange::Closed));
    assert_eq!(server.requests(), 0);
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-text.json")).unwrap()
}

// Fields drop in order: the app and its store close before the directory is removed.
struct Harness { app: crate::test_app::MockApp, _directory: tempfile::TempDir }

fn setup(origin: &str, root: Value, messages: Option<Value>) -> Harness { setup_character(origin, root, messages, json!({})) }

// `character` replaces the fixture character's fields it names.
fn setup_character(origin: &str, root: Value, messages: Option<Value>, character_fields: Value) -> Harness {
    let fixture = fixture();
    let mut database = fixture["root"].clone();
    database["ollamaURL"] = json!(origin);
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = messages.unwrap_or_else(|| fixture["messages"].clone());
    let mut character = fixture["character"].clone();
    for (key, value) in character_fields.as_object().unwrap() { character[key] = value.clone(); }
    character["chats"] = json!([conversation]);
    setup_database(database, fixture["preset"].clone(), character)
}

fn setup_database(database: Value, preset: Value, character: Value) -> Harness {
    setup_presets(database, &[preset], character)
}

fn setup_presets(database: Value, presets: &[Value], character: Value) -> Harness {
    setup_records(database, presets, &[character])
}

fn setup_characters(database: Value, preset: Value, characters: &[Value]) -> Harness {
    setup_records(database, &[preset], characters)
}

fn setup_records(database: Value, presets: &[Value], characters: &[Value]) -> Harness {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &database).unwrap();
    store.replace_put_presets(&stage.staging_id, presets).unwrap();
    store.replace_add_characters(&stage.staging_id, characters).unwrap();
    store.replace_commit(&stage.staging_id, Some(0)).unwrap();
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::with_test_store(store));
    commands::host_init(USER_AGENT).unwrap();
    Harness { app, _directory: directory }
}

// A guard against a hung owner, not a timing assertion.
async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), future).await.expect("native generation did not progress")
}

impl Harness {
    fn handle(&self) -> AppHandle<MockRuntime> { self.app.handle().clone() }
    fn state(&self) -> tauri::State<'_, PersistentStoreState> { self.app.state::<PersistentStoreState>() }
    fn revision(&self) -> i64 { with_store(self.state(), |store| store.revision()).unwrap() }
    fn messages(&self) -> Vec<Value> {
        with_store(self.state(), |store| store.read_conversation("character", "conversation", None)).unwrap().unwrap().value["message"].as_array().unwrap().clone()
    }
    fn conversation(&self) -> Value {
        with_store(self.state(), |store| store.read_conversation("character", "conversation", None)).unwrap().unwrap().value
    }
    fn lease(&self, revision: i64) -> Value {
        json!({ "token": with_store_mut(self.state(), |store| store.acquire_revision(revision)).unwrap().lease, "revision": revision })
    }
    fn reserve_request(&self) -> Value {
        let (revision, library, authority) = with_store(self.state(), |store| Ok((store.revision()?, store.library_identity()?, store.lww_binding_authority()?))).unwrap();
        // The request crosses IPC as the J1 facade writes it.
        json!({ "characterId": "character", "conversationId": "conversation", "expectedRevision": revision,
            "libraryIdentity": library, "bindingAuthority": authority, "effectivePresetId": "preset-a", "intent": { "kind": "ordinary" } })
    }
    async fn reserve_request_value(&self, request: Value) -> StoreResult<Reservation> {
        commands::reserve(self.handle(), serde_json::from_value(request).unwrap()).await
    }
    async fn reservation(&self) -> Reservation {
        self.reserve_request_value(self.reserve_request()).await.unwrap()
    }
    // A reservation carrying the WebView's host capture as `captureNativeHost` writes it.
    async fn reservation_with_host(&self, host: Value) -> Reservation {
        let mut request = self.reserve_request();
        request["host"] = host;
        self.reserve_request_value(request).await.unwrap()
    }
    async fn reserve(&self) -> Ticket {
        match self.reservation().await { Reservation::Ticket { ticket, .. } => ticket, other => panic!("not reserved: {other:?}") }
    }
    async fn execute(&self, ticket: &Ticket) -> RouteStatus { commands::execute(self.handle(), ticket.clone()).await.unwrap() }
    async fn status(&self, ticket: &Ticket) -> RouteStatus { commands::status(self.handle(), ticket.clone(), None).await.unwrap() }
    // A change between two reads is reported only at the next change, so later reads wait briefly.
    async fn wait_until(&self, ticket: &Ticket, done: impl Fn(&RouteStatus) -> bool) -> RouteStatus {
        bounded(async {
            let mut wait = None;
            loop {
                let status = commands::status(self.handle(), ticket.clone(), wait).await.unwrap();
                if done(&status) { return status; }
                wait = Some(1_000);
            }
        }).await
    }
    async fn settled(&self, ticket: &Ticket) -> RouteStatus { self.wait_until(ticket, |status| status.phase.terminal()).await }
    async fn issued(&self, ticket: &Ticket) -> RouteStatus {
        self.wait_until(ticket, |status| status.dispatch == RouteDispatch::Issued || status.phase.terminal()).await
    }
    async fn active(&self) -> Vec<Ticket> {
        commands::active(self.handle()).await.unwrap().into_iter().map(|status| status.ticket).collect()
    }
}

fn messages_key() -> String { UnitKey::new(&["messages", "character", "conversation"]).unwrap().as_str().to_owned() }

fn effect_keys() -> Vec<String> {
    vec![r#"["root","statics"]"#.into(), r#"["character","character","lastInteraction"]"#.into(),
        r#"["conversation","character","conversation","scriptstate"]"#.into(),
        r#"["conversation","character","conversation","note"]"#.into(),
        r#"["conversation","character","conversation","lastMemory"]"#.into()]
}

fn affected_keys() -> Vec<String> { let mut keys = effect_keys(); keys.push(messages_key()); keys }

fn assert_effect_receipts(proof: &commands::Proof) {
    assert!(!proof.receipts.effects.is_empty());
    for receipt in &proof.receipts.effects {
        assert_eq!(keys(receipt), BTreeSet::from(["requestId", "intentDigest", "receiptRevision"]));
        assert!(!receipt["requestId"].as_str().unwrap().is_empty());
        assert!(!receipt["intentDigest"].as_str().unwrap().is_empty());
        assert!(receipt["receiptRevision"].as_i64().unwrap() <= proof.revision);
    }
}

fn keys(value: &Value) -> BTreeSet<&str> { value.as_object().unwrap().keys().map(String::as_str).collect() }

#[test]
fn hypa_v3_window_counts_the_selected_preset_minimum_of_enabled_rows() {
    use crate::persistent_store::generation::preparation_tests;
    use risunest_records::message::Disabled;

    let messages = (0..6).map(|index| json!({"role":"user","data":"Synthetic question.","chatId":format!("m{index}")})).collect::<Vec<_>>();
    let data = preparation_tests::database(&json!({"character":{"supaMemory":true},"messages":messages,
        "root":{"hypaV3":true,"hypaV3PresetId":1,"hypaV3Presets":[
            {"settings":{"queryChatCount":1,"similarMemoryRatio":0}},
            {"settings":{"queryChatCount":4,"preserveOrphanedMemory":true,"similarMemoryRatio":0}}
        ]}}));
    let (_directory, mut store, intent) = preparation_tests::stored(&data);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let (mut selector, _, settings) = service::history_window_selector(&snapshot, snapshot.history.total(), 1.0).unwrap().unwrap();
    assert!(settings.unwrap().preserve_orphaned_memory);
    for (index, disabled) in [Disabled::No, Disabled::Yes, Disabled::No, Disabled::No, Disabled::No].into_iter().enumerate() {
        assert_eq!(selector.next(), Some(5 - index));
        selector.push(disabled, || Ok::<u64, ()>(10_000)).unwrap();
    }
    assert_eq!(selector.next(), None);
    assert_eq!((selector.finish().start, selector.finish().enabled), (1, 4));
}

#[tokio::test]
async fn windowed_hypa_v3_refuses_experimental_and_local_similarity_before_reservation_or_writes() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    for (settings, refusal) in [
        (json!({"useExperimentalImpl":true,"similarMemoryRatio":0.0}), "memory"),
        (json!({"similarMemoryRatio":0.4}), "memory-local-embedding"),
    ] {
        let harness = setup_character(&server.origin, json!({"hypaV3":true,"hypaV3Settings":settings,"hypaModel":"MiniLM"}),
            None, json!({"supaMemory":true}));
        let before = harness.messages();
        let revision = harness.revision();
        let mut request = harness.reserve_request();
        request["historyWindow"] = json!({"multiplier": 1.0});
        assert!(matches!(harness.reserve_request_value(request).await.unwrap(),
            Reservation::Unsupported { unsupported } if unsupported == refusal));
        assert!(harness.active().await.is_empty());
        assert_eq!(harness.revision(), revision);
        assert_eq!(harness.messages(), before);
        assert_eq!(server.requests(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hypa_v3_replays_cold_and_warm_and_settles_a_held_query() {
    for model in ["MiniLM", "nomicGPU"] {
        compare_local_embedding("hypav3-remote-similarity-picks-middle", false, Some(model)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hanurai_replays_cold_and_warm_and_finishes_inference_after_stop() {
    compare_local_embedding("hanurai-remote-embedding", false, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hypa_v2_replays_cold_and_warm_and_finishes_inference_after_stop() {
    compare_local_embedding("hypav2-remote-embedding", false, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hypa_v2_without_documents_still_queries_recent_chats() {
    compare_local_embedding("hypav2-remote-embedding", true, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_legacy_hypa_retrieves_before_summary() {
    for selected in [None, Some("bgeM3KoGPU")] {
        compare_local_embedding("legacy-hypa-ranked-stored-resume", false, selected).await;
    }
}

async fn compare_local_embedding(case_id: &str, no_documents: bool, selected: Option<&str>) {
    use super::host_port::HostExchange;
    use base64::{Engine, engine::general_purpose::STANDARD};

    // Only the inference boundary changes from the captured embedding HTTP response to a WebView answer.
    let corpus: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.expected.json")).unwrap();
    let entry = corpus["cases"].as_array().unwrap().iter().find(|case| case["id"] == case_id).unwrap();
    let hypa_v2 = entry["mode"] == "hypav2";
    let legacy = entry["mode"] == "supa" && entry["root"]["hypaMemory"] == true;
    let drains_on_stop = hypa_v2 || entry["mode"] == "hanurai" || legacy;
    let steps = entry["steps"].as_array().unwrap();
    let doc_position = steps.iter().position(|step| step["phase"] == "embedding").unwrap();
    let embedding_end = steps.iter().rposition(|step| step["phase"] == "embedding").unwrap() + 1;
    let documents = steps[doc_position]["vectors"].as_array().unwrap();
    let dimensions = documents[0].as_array().unwrap().len();
    let result = &capture["cases"].as_array().unwrap().iter().find(|case| case["id"] == case_id).unwrap()["result"];
    let cache = if no_documents { (0, 0) }
        else { (result["embeddingCache"].as_array().unwrap().len() as u64, (documents.len() * dimensions * 4) as u64) };
    let trace = result["trace"].as_array().unwrap();
    let main = trace.last().unwrap()["body"].as_str().unwrap();
    let output = &result["output"]["data"];
    let summary_position = steps.iter().position(|step| step["phase"] == "summary").filter(|_| !no_documents);
    let summary = summary_position.map(|i| {
        (trace[i]["body"].as_str().unwrap().as_bytes().to_vec(), reply(steps[i]["content"].clone()))
    });
    let server = loopback::serve_replies("200 OK", &reply(output.clone()), true, summary).await;
    let base = &corpus["base"];
    let mut root = base["root"].as_object().unwrap().clone();
    root.extend(entry["root"].as_object().unwrap().clone());
    root.remove("hypaCustomSettings");
    if let Some(model) = selected { root.insert("hypaModel".into(), json!(model)); }
    else { root.remove("hypaModel"); }
    let model = selected.unwrap_or("MiniLM");
    if hypa_v2 { root.remove("supaMemoryKey"); }
    root.insert("ollamaURL".into(), json!(server.origin));
    let mut conversation = base["conversation"].as_object().unwrap().clone();
    if let Some(fields) = entry["conversation"].as_object() { conversation.extend(fields.clone()); }
    conversation.insert("message".into(), base["messages"].clone());
    let mut character = base["character"].clone();
    let mut attempts = vec![("conversation", Phase::Completed), ("warm", Phase::Completed), ("stopped", Phase::Cancelled)];
    if drains_on_stop { attempts.extend([("stopped-documents", Phase::Cancelled), ("stopped-error", Phase::Cancelled)]); }
    if !drains_on_stop || legacy { attempts.push(("failed", Phase::Failed)); }
    attempts.push(("lost", Phase::Failed));
    if no_documents { attempts.truncate(1); }
    let conversations = attempts.iter().map(|(id, _)| {
        let mut copy = conversation.clone();
        copy.insert("id".into(), json!(id));
        if hypa_v2 && *id == "stopped-error" {
            copy.insert("hypaV2Data".into(), json!({"lastMainChunkID":0,"chunks":[],"mainChunks":[]}));
        }
        Value::Object(copy)
    }).collect::<Vec<_>>();
    character["chats"] = json!(conversations);
    let mut preset = base["preset"].as_object().unwrap().clone();
    if !no_documents {
        if let Some(fields) = entry["preset"].as_object() { preset.extend(fields.clone()); }
    }
    let mut harness = setup_database(Value::Object(root), Value::Object(preset), character);
    // Legacy Hypa needs a renderer only if it reaches ranking, checked by the owner tests.
    if !legacy {
        let dormant_port = bounded(harness.reservation()).await;
        assert!(matches!(dormant_port, Reservation::Unsupported { unsupported } if unsupported == "memory-local-embedding"));
        assert!(harness.active().await.is_empty());
    }

    let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},
        "regexExcluded":false,"localMiniLM":true});
    for (index, (conversation_id, phase)) in attempts.into_iter().enumerate() {
        let stop_on_documents = conversation_id == "stopped-documents";
        let stop_then_error = conversation_id == "stopped-error";
        let renderer_lost = conversation_id == "lost";
        let drains = drains_on_stop && phase == Phase::Cancelled;
        if stop_on_documents {
            with_store_mut(harness.state(), |store| store.device_store_mut()?.clear_hypa_embeddings()).unwrap();
        }
        let cold = index == 0 || stop_on_documents;
        let before = with_store(harness.state(), |store| store.read_conversation("character", conversation_id, None))
            .unwrap().unwrap().value;
        let usage = || with_store(harness.state(), |store| store.device_store()?.hypa_embedding_usage()).unwrap();
        let device_revision = with_store(harness.state(), |store| store.device_store()?.revision()).unwrap();
        let requests_before = server.requests();
        assert_eq!(usage(), if cold { (0, 0) } else { cache });
        let mut request = harness.reserve_request();
        request["conversationId"] = json!(conversation_id);
        request["host"] = host.clone();
        let reserved = bounded(harness.reserve_request_value(request)).await.unwrap();
        let Reservation::Ticket { ticket, local_embedding: true, finish_local_embedding_on_stop, .. } = reserved
            else { panic!("{model} must reserve: {reserved:?}") };
        assert_eq!(finish_local_embedding_on_stop, drains_on_stop);
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
            consumer.clone(), true, holding, answer, wait);
        assert!(matches!(exchange(None, None, None).await.unwrap(), HostExchange::Idle), "dry admission offers no inference");
        assert_eq!(usage(), if cold { (0, 0) } else { cache });
        assert_eq!(server.requests(), requests_before);

        let execution = spawn_execute(&harness, &ticket);
        let first_query = doc_position + 1;
        let first = doc_position + usize::from(!cold || no_documents);
        let completes_search = phase == Phase::Completed || (drains && !stop_then_error);
        let last = if completes_search { embedding_end } else { first_query + 1 };
        let sent_summary = summary_position.filter(|&i| i < doc_position || completes_search);
        let summary_count = usize::from(sent_summary.is_some());
        for position in first..last {
            let expected_input: Value = serde_json::from_str(trace[position]["body"].as_str().unwrap()).unwrap();
            let texts = if position == doc_position { expected_input["input"].clone() } else { json!([expected_input["input"]]) };
            let offered = exchange(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = offered else { panic!("expected a {model} call: {offered:?}") };
            assert_eq!(serde_json::to_value(&offered).unwrap()["call"], json!({"kind":"embed","model":model,"texts":texts}),
                "memory embedding model and inputs");
            assert_eq!(server.requests(), requests_before + usize::from(summary_position.is_some_and(|i| i < position)),
                "only a summary preceding retrieval can have been sent");
            if position == first_query { assert_eq!(usage(), cache, "expected document cache before a query"); }
            if drains && position == doc_position + usize::from(!stop_on_documents) {
                let stopped = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
                assert_eq!((stopped.phase, stopped.cancel_decision), (Phase::Running, Some(CancelReason::User)));
                assert!(matches!(exchange(Some(id), None, None).await.unwrap(), HostExchange::Idle),
                    "the held inference stays active after Stop for this memory mode");
                if stop_on_documents { assert_eq!(usage(), (0, 0), "no document reply arrived before Stop"); }
            }
            let answer = if stop_then_error || (phase == Phase::Failed && !renderer_lost) {
                json!({"ok":false,"message":"Synthetic local query failure."})
            } else {
                let vectors = steps[position]["vectors"].as_array().unwrap();
                let bytes = vectors.iter().flat_map(|row| row.as_array().unwrap())
                    .flat_map(|component| (component.as_f64().unwrap() as f32).to_le_bytes()).collect::<Vec<_>>();
                json!({"ok":true,"value":{"dimensions":dimensions,"data":STANDARD.encode(bytes)}})
            };
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
            if (phase == Phase::Cancelled && !drains) || renderer_lost {
                if renderer_lost {
                    // The page can release settings before the held inference loses its own host.
                    let settings = uuid::Uuid::new_v4().to_string();
                    if hypa_v2 {
                        let update = commands::update_preparation_bans(harness.handle(), ticket.clone(), settings.clone(), vec!["Hangul".into()]).await.unwrap();
                        assert!(matches!(update, HostExchange::Idle));
                    }
                    let release = commands::release_ban_updates(harness.handle(), ticket.clone(), settings).await.unwrap();
                    assert!(matches!(release, HostExchange::Closed));
                    harness.state().reset_renderer_session().unwrap();
                }
                else { commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap(); }
                assert!(match exchange(Some(id), None, Some(25_000)).await.unwrap() {
                    HostExchange::Cancelled { id: cancelled } => cancelled == id,
                    HostExchange::Closed => true,
                    _ => false,
                }, "{conversation_id}: the held callback is released");
                assert!(matches!(exchange(Some(id), Some(part), Some(25_000)).await.unwrap(), HostExchange::Closed),
                    "{conversation_id}: late inference cannot complete the held callback");
                break;
            }
            exchange(Some(id), Some(part), None).await.unwrap();
        }
        if index == 0 {
            server.requested(requests_before + summary_count + 1).await;
            if hypa_v2 && !no_documents {
                let saved = harness.conversation();
                assert_eq!(saved["hypaV2Data"], trace.last().unwrap()["jsonMemory"]["hypaV2Data"]["value"],
                    "V2 memory is durable before the held primary response");
                assert_eq!(saved["lastMemory"], before["lastMemory"]);
            }
            if legacy {
                let saved = harness.conversation();
                for field in ["supaMemoryData", "lastMemory"] {
                    assert_eq!(saved[field], trace.last().unwrap()["jsonMemory"][field]["value"],
                        "{field} is durable before the held primary response");
                }
            }
            assert!(matches!(commands::release_preparation_host(harness.handle(), ticket.clone(), consumer).await.unwrap(),
                HostExchange::Closed));
            let issued = harness.status(&ticket).await;
            assert_eq!((issued.phase, issued.dispatch, issued.cancel_decision), (Phase::Running, RouteDispatch::Issued, None),
                "the preparation host release cannot cancel a held primary");
            server.release();
        }
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, phase, "{conversation_id}");
        assert_eq!(server.requests(), requests_before + summary_count + usize::from(phase == Phase::Completed));
        let bodies = server.bodies();
        if let Some(i) = sent_summary {
            assert_eq!(bodies[requests_before].as_slice(), trace[i]["body"].as_str().unwrap().as_bytes(), "exact summary wire");
        }
        let reopened = PersistentStore::open(harness._directory.path()).unwrap();
        let restored = reopened.read_conversation("character", conversation_id, None).unwrap().unwrap().value;
        assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), cache);
        if !cold { assert_eq!(reopened.device_store().unwrap().revision().unwrap(), device_revision); }
        if phase == Phase::Completed {
            assert_eq!(status.dispatch, RouteDispatch::Issued);
            assert_eq!(status.output, RouteOutput::Committed);
            if no_documents {
                let primary: Value = serde_json::from_slice(bodies.last().unwrap()).unwrap();
                let messages = primary["messages"].as_array().unwrap();
                let tail = before["message"].as_array().unwrap().last().unwrap();
                assert!(messages.iter().any(|message| message["content"] == tail["data"]));
                assert_eq!(restored["hypaV2Data"], json!({"lastMainChunkID":0,"chunks":[],"mainChunks":[]}));
                assert_eq!(restored["lastMemory"], before["lastMemory"]);
            } else {
                assert_eq!(bodies.last().unwrap(), main.as_bytes());
                for field in ["supaMemoryData", "hypaV2Data", "hypaV3Data", "lastMemory"] {
                    let captured = &result["afterReloadStored"][field];
                    assert_eq!(restored.get(field), captured.get("value"), "{conversation_id}: {field}");
                }
            }
            let messages = restored["message"].as_array().unwrap();
            assert_eq!(&messages[..messages.len()-1], before["message"].as_array().unwrap());
            assert_eq!(messages.last().unwrap()["data"], *output);
        } else {
            assert_eq!((status.dispatch, status.output), (RouteDispatch::None, RouteOutput::None));
            let mut expected = before;
            if hypa_v2 && drains && !stop_then_error {
                expected["hypaV2Data"] = result["afterReloadStored"]["hypaV2Data"]["value"].clone();
            }
            if legacy && completes_search {
                for field in ["supaMemoryData", "lastMemory"] {
                    expected[field] = result["afterReloadStored"][field]["value"].clone();
                }
            }
            assert_eq!(restored, expected);
            if phase == Phase::Cancelled { assert!(status.failure.is_none()); }
            else {
                let failure = status.failure.unwrap();
                let message = if renderer_lost { "Local embedding host is unavailable." } else { "Synthetic local query failure." };
                assert_eq!(failure.category, "memory");
                let expected = if drains_on_stop { message.to_owned() } else { format!("[HypaV3] Similarity search failed: Error: {message}") };
                assert_eq!(failure.sdk_message.as_deref(), Some(expected.as_str()));
            }
        }
        if index == 0 {
            // Recover a new app wrapper around the original store and send the same pre-reply history.
            let Harness { app, _directory } = harness;
            drop(app);
            let app = crate::test_app::mock_app();
            app.manage(PersistentStoreState::with_test_store(reopened));
            harness = Harness { app, _directory };
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn succ_executes_once_and_reports_the_committed_reply_in_the_frozen_shapes() {
    for windowed in [false, true] {
        assert_committed_reply_shape(windowed).await;
    }
}

async fn assert_committed_reply_shape(windowed: bool) {
    let server = serve("200 OK", &reply(json!(" Synthetic response. ")), false).await;
    let messages = windowed.then(|| {
        let mut messages = fixture()["messages"].clone();
        messages[0]["chatId"] = Value::Null;
        messages[1]["disabled"] = json!("allBefore");
        messages
    });
    let harness = setup(&server.origin, json!({}), messages);
    let before = harness.messages();
    let mut request = harness.reserve_request();
    if windowed {
        request["historyWindow"] = json!({"multiplier": 1.0});
    }
    let ticket = match harness.reserve_request_value(request).await.unwrap() {
        Reservation::Ticket { ticket, .. } => ticket,
        other => panic!("not reserved: {other:?}"),
    };
    let first = harness.execute(&ticket).await;
    assert_eq!((first.character_id.as_str(), first.conversation_id.as_str()), ("character", "conversation"));
    // A second execute reports the same operation and never starts another owner.
    assert_eq!(harness.execute(&ticket).await.ticket, ticket);
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase.clone(), status.dispatch, status.output, status.cancel_decision, status.failure.clone()),
        (Phase::Completed, RouteDispatch::Issued, RouteOutput::Committed, None, None));
    assert!(!status.diagnostics_available);
    assert_eq!(server.requests(), 1);
    assert_eq!(server.user_agents(), [USER_AGENT]);
    let bodies = server.bodies();
    let request = std::str::from_utf8(&bodies[0]).unwrap();
    assert!(request.contains("Second question."));
    assert_eq!(request.contains("First question."), !windowed);
    let stored = harness.messages();
    assert_eq!(stored.len(), before.len() + 1);
    assert_eq!(&stored[..before.len()], &before);
    let row = stored.last().unwrap();
    assert_eq!((row["data"].as_str(), row["chatId"].as_str()), (Some("Synthetic response."), Some(status.message_id.as_str())));

    let value = serde_json::to_value(&status).unwrap();
    assert_eq!(keys(&value), BTreeSet::from(["ticket", "characterId", "conversationId", "phase", "messageId", "checkpoint", "committedRevision",
        "pendingCommit", "preparationReady", "preparationError", "stopped", "dispatch", "output", "cancelDecision", "failure", "diagnosticsAvailable", "streaming",
        "speech"]));
    assert_eq!(value["streaming"], false);
    assert_eq!(value["speech"], json!([{"text":"Synthetic response.","streamed":false}]));
    assert!(value["ticket"]["epoch"].is_string() && value["ticket"]["sequence"].is_string() && value["checkpoint"] == "1");
    assert_eq!((&value["phase"], &value["dispatch"], &value["output"]), (&json!("completed"), &json!("issued"), &json!("committed")));

    let proof = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
    assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.output_message_id.clone()), ("completed", affected_keys(), Some(status.message_id.clone())));
    assert!(proof.receipts.output.is_some() && proof.receipts.normalization.is_none());
    assert_effect_receipts(&proof);
    assert_eq!((proof.id_deltas.clone(), proof.mapping_unavailable, proof.failed_with_output), (Some(Vec::new()), false, false));
    assert_eq!(proof.revision, harness.revision());
    let value = serde_json::to_value(&proof).unwrap();
    assert_eq!(keys(&value), BTreeSet::from(["ticket", "revision", "at", "affectedUnitKeys", "outputMessageId", "receipts", "idDeltas",
        "mappingUnavailable", "failedWithOutput"]));
    assert!(value["receipts"]["output"]["sourceSequence"].is_string());
    assert!(harness.active().await.is_empty());
}

static BAN_EDIT: std::sync::Mutex<Option<(Ticket, std::sync::Arc<commands::SegmentGate>)>> = std::sync::Mutex::new(None);

pub(super) fn ban_edit_pause(ticket: &Ticket) {
    let edit = BAN_EDIT.lock().unwrap().take_if(|(entry, _)| entry == ticket);
    if let Some((_, gate)) = edit { gate.hold(); }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charset_clear_acknowledged_at_promotion_reaches_the_buffered_reply() {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("안녕")), true).await;
    let harness = setup(&server.origin, json!({"useStreaming":false,"banCharacterset":["Hang"]}), None);
    let ticket = harness.reserve().await;
    let joined = commands::hold_join(&ticket);
    let (execute, _control, _registration, release) = hold_worker(&harness, &ticket).await;

    // Read the preparing status, then let promotion capture the old list before the edit reaches the registry.
    let edit = std::sync::Arc::new(commands::SegmentGate::default());
    *BAN_EDIT.lock().unwrap() = Some((ticket.clone(), edit.clone()));
    let clear = tokio::spawn(commands::update_preparation_bans(harness.handle(), ticket.clone(), uuid::Uuid::new_v4().to_string(), vec![]));
    bounded(edit.reached.notified()).await;
    release.send(()).unwrap();
    bounded(joined.reached.notified()).await;
    edit.release(false);
    assert!(matches!(bounded(clear).await.unwrap().unwrap(), HostExchange::Idle));
    joined.release.notify_one();

    server.release_through(1);
    let status = tokio::select! {
        status = async { bounded(execute).await.unwrap().unwrap(); harness.settled(&ticket).await } => status,
        _ = server.requested(2) => panic!("the acknowledged clear was lost at promotion and retried the main request"),
    };
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    assert_eq!(request["stream"], false);
    assert_eq!(harness.messages().last().unwrap()["data"], "안녕");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charset_reservation_exposes_initial_bans_and_main_retry_scope() {
    let server = serve("200 OK", "", false).await;
    for (streaming, escape, bans) in [
        (false, false, json!(["Hang", "Latin"])),
        (true, true, json!(["Latin"])),
        (true, false, json!(["Hang"])),
        (true, false, json!([])),
        (false, false, json!([])),
    ] {
        let harness = setup_character(&server.origin, json!({"useStreaming": streaming, "banCharacterset": bans}),
            None, json!({"escapeOutput": escape}));
        let reservation = harness.reservation().await;
        let value = serde_json::to_value(&reservation).unwrap();
        assert!(value.get("ticket").is_some(), "{reservation:?}");
        assert_eq!(value.get("preparationOnlyBans").cloned(), (streaming && !escape).then_some(json!(true)), "{value}");
        if !bans.as_array().unwrap().is_empty() {
            assert_eq!(value.get("banCharacterset"), Some(&bans), "the page needs the reserved list even for buffered preparation alone");
        } else {
            assert!(value.get("banCharacterset").is_none(), "{value}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reservation_refusal_names_the_unsupported_setting() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let over_limit = json!(vec![json!({ "role": "user", "data": "Synthetic history." }); 4097]);
    for (root, messages, character, name) in [
        (json!({ "banCharacterset": ["NotAScript"] }), None, json!({}), "banCharacterset"),
        (json!({}), Some(over_limit), json!({}), "historyReadLimit"),
    ] {
        let harness = setup_character(&server.origin, root, messages, character);
        let revision = harness.revision();
        let reservation = harness.reservation().await;
        assert_eq!(serde_json::to_value(&reservation).unwrap(), json!({ "unsupported": name }));
        assert_eq!(harness.revision(), revision);
        assert!(with_store(harness.state(), |store| store.generation_active()).unwrap().is_empty());
        assert_eq!(server.requests(), 0);
    }
}

#[tokio::test]
async fn remote_tool_reservation_starts_the_page_only_for_an_admitted_remote() {
    let server = serve("200 OK", "", false).await;
    let remote = format!("{}/mcp", server.origin);
    let wrapped = format!("stdio:{}", json!({"url":remote}));
    let stdio_refusal = cfg!(mobile).then_some("tools.stdio");
    for (entries, format, refusal, remote_page) in [
        (vec!["internal:dice"], 0, None, false),
        (vec![r#"stdio:{"command":"node","args":["synthetic.js"]}"#], 0, stdio_refusal, !cfg!(mobile)),
        (vec!["stdio:not json"], 0, stdio_refusal, false),
        (vec![remote.as_str()], 0, None, true),
        (vec!["internal:dice", wrapped.as_str()], 0, None, true),
        (vec![remote.as_str()], 18, Some("tools.loop"), false),
        (vec!["internal:dice", remote.as_str(), "internal:fs"], 0, Some("tools.fs"), false),
    ] {
        let mut card = fixture();
        let ids: Vec<_> = (0..entries.len()).map(|index| format!("m{index}")).collect();
        card["root"]["modules"] = ids.iter().zip(&entries).map(|(id, url)| json!({"id":id,"mcp":{"url":url}})).collect();
        card["root"]["enabledModules"] = json!(ids);
        card["root"]["customTokenizer"] = json!("tik");
        card["preset"]["aiModel"] = json!("reverse_proxy");
        card["preset"]["customAPIFormat"] = json!(format);
        card["preset"]["forceReplaceUrl"] = json!(format!("{}/v1/chat/completions", server.origin));
        card["conversation"]["message"] = json!([{"role":"char","data":"Continue here.","chatId":"tail"}]);
        card["character"]["chats"] = json!([card["conversation"]]);
        let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
        let revision = harness.revision();
        let mut request = harness.reserve_request();
        if format == 0 { request["intent"] = json!({"kind":"continue"}); }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        if let Some(name) = refusal {
            assert_eq!(reservation, Reservation::Unsupported { unsupported: name.into() }, "{entries:?}");
            assert!(harness.active().await.is_empty());
        } else {
            let value = serde_json::to_value(&reservation).unwrap();
            assert!(value["ticket"].is_object(), "{entries:?} {reservation:?}");
            assert_eq!(value.get("remoteMcp"), remote_page.then_some(&Value::Bool(true)), "remote page flag: {entries:?}");
        }
        assert_eq!(harness.revision(), revision);
        assert_eq!(server.requests(), 0);
    }
}

// The character escapes its output, so the send is buffered whatever `useStreaming` says, as the TS stream oracle's
// `escape-output` row records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escaped_send_with_streaming_on_is_reserved_buffered_and_stores_the_escaped_reply() {
    let server = serve("200 OK", &reply(json!("Hello {{user}}.")), false).await;
    let harness = setup_character(&server.origin, json!({ "useStreaming": true }), None, json!({ "escapeOutput": true }));
    let ticket = match harness.reservation().await {
        Reservation::Ticket { ticket, .. } => ticket,
        other => panic!("not reserved: {other:?}"),
    };
    assert!(!harness.status(&ticket).await.streaming);
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase.clone(), status.output, status.streaming), (Phase::Completed, RouteOutput::Committed, false));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(serde_json::from_slice::<Value>(&bodies[0]).unwrap()["stream"], false);
    assert_eq!(harness.messages().last().unwrap()["data"], "Hello \u{e9b8}\u{e9b8}user\u{e9b9}\u{e9b9}.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preset_chain_uses_applied_profile_for_preview_and_send() {
    for supported in [false, true] {
        let server = serve("200 OK", &reply(json!("Preset reply.")), false).await;
        let seed = fixture();
        let mut root = seed["root"].clone();
        root["ollamaURL"] = json!(server.origin);
        root["presetChain"] = json!(" Chosen ");
        root["botPresetsId"] = json!("preset-a");
        let mut character = seed["character"].clone();
        character["chats"] = json!([seed["conversation"]]);
        character["chats"][0]["message"] = seed["messages"].clone();
        let mut presets = [seed["preset"].clone(), seed["preset"].clone()];
        presets[1]["id"] = json!("preset-b");
        presets[1]["name"] = json!("Chosen");
        presets[1]["mainPrompt"] = json!("Chosen main.");
        // Only one of the two profiles can send. Resolving against the GUI selection reverses both outcomes.
        presets[if supported { 0 } else { 1 }]["aiModel"] = json!("xcustom:::missing");
        let catalog = presets.iter().map(|preset| json!({"id":preset["id"],"name":preset["name"]})).collect::<Vec<_>>();
        let choice = commands::native_generation_preset_chain(root["presetChain"].as_str().unwrap().into(),
            serde_json::from_value(json!(catalog)).unwrap()).await.unwrap();
        let choice = serde_json::to_value(choice).unwrap();
        assert_eq!(choice, json!({"id":"preset-b","missing":null}));
        let harness = setup_presets(root, &presets, character);
        let revision = harness.revision();
        let mut request = harness.reserve_request();
        request["effectivePresetId"] = choice["id"].clone();
        let mut preview = request.clone();
        preview["kind"] = json!("body");
        let preview = commands::preview(harness.handle(), serde_json::from_value(preview).unwrap()).await.unwrap();
        assert_eq!(harness.revision(), revision);
        assert!(harness.active().await.is_empty());
        assert_eq!(server.requests(), 0);
        let reservation = harness.reserve_request_value(request).await.unwrap();
        if !supported {
            assert_eq!(serde_json::to_value(preview).unwrap(), json!({"unsupported":"model"}));
            assert_eq!(reservation, Reservation::Unsupported { unsupported: "model".into() });
            assert_eq!(harness.revision(), revision);
            assert!(harness.active().await.is_empty());
            assert_eq!(server.requests(), 0);
            continue;
        }
        let commands::Preview::Body { body } = preview else { panic!("chain did not preview") };
        let shown: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(shown["body"]["messages"][0]["content"], "Chosen main.");
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
        assert_eq!(server.requests(), 1);
        let sent: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(sent["messages"], shown["body"]["messages"]);
        assert_eq!(harness.messages().last().unwrap()["data"], "Preset reply.");
        let saved = with_store(harness.state(), |store| store.read_root(None)).unwrap().value;
        assert_eq!(saved["botPresetsId"], "preset-a");
    }
}

#[tokio::test]
async fn reserve_command_uses_the_bound_claude_preset_with_or_without_batching() {
    let captures: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/native-generation/anthropic/send.expected.json")).unwrap();
    let database = &captures["cases"][0]["result"]["database"];
    assert_eq!(database["preset"]["aiModel"], "claude-sonnet-4-6");
    let mut preset = database["preset"].clone();
    preset["promptTemplate"] = super::anthropic_transport::tests::shipped_oai2_template(&preset["promptTemplate"]);
    for batching in [false, true] {
        let mut root = database["root"].clone();
        root["aiModel"] = json!("ollama-hosted");
        root["claudeBatching"] = json!(batching);
        root["promptTemplate"] = preset["promptTemplate"].clone();
        let harness = setup_database(root, preset.clone(), database["character"].clone());
        let revision = harness.revision();
        let before = harness.messages();
        let reservation = harness.reservation().await;
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("Sonnet did not reserve: {reservation:?}") };
        let status = harness.status(&ticket).await;
        assert_eq!((status.phase, status.dispatch), (Phase::Reserved, RouteDispatch::None));
        let status = commands::cancel(harness.handle(), ticket, CancelReason::User).await.unwrap();
        assert_eq!((status.phase, status.dispatch), (Phase::Cancelled, RouteDispatch::None));
        assert_eq!(harness.revision(), revision);
        assert_eq!(harness.messages(), before);
    }
}

#[tokio::test]
async fn custom_api_command_uses_the_bound_numeric_format_and_persists_the_reply() {
    use super::anthropic_transport::tests::completion;
    let server = serve("200 OK", &completion("Synthetic proxy reply.").to_string(), false).await;
    let database = fixture();
    let mut character = database["character"].clone();
    let mut conversation = database["conversation"].clone();
    conversation["message"] = database["messages"].clone();
    character["chats"] = json!([conversation]);
    for format in [json!("2"), json!(22), json!(2)] {
        let mut root = database["root"].clone();
        root["aiModel"] = json!("ollama-hosted");
        root["customAPIFormat"] = json!(0);
        root["customTokenizer"] = json!("claude");
        let mut preset = database["preset"].clone();
        preset["aiModel"] = json!("reverse_proxy");
        preset["customAPIFormat"] = format.clone();
        preset["customProxyRequestModel"] = json!("synthetic-proxy");
        preset["forceReplaceUrl"] = json!(format!("{}/fixture", server.origin));
        let harness = setup_database(root, preset, character.clone());
        let before = harness.messages().len();
        let revision = harness.revision();
        let reservation = harness.reservation().await;
        assert_eq!(server.requests(), 0, "{format}");
        if format != 2 {
            assert_eq!(reservation, Reservation::Unsupported { unsupported: "model".into() });
            assert!(harness.active().await.is_empty());
            assert_eq!(harness.revision(), revision);
            continue;
        }
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("numeric Anthropic format did not reserve: {reservation:?}") };
        let _ = harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.dispatch, status.output), (Phase::Completed, RouteDispatch::Issued, RouteOutput::Committed));
        let messages = harness.messages();
        assert_eq!(messages.len(), before + 1);
        let row = messages.last().unwrap();
        assert_eq!(row["data"], "Synthetic proxy reply.");
        assert_eq!(row["generationInfo"]["model"], "custom-synthetic-proxy");
        assert_eq!(server.requests(), 1);
        let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(body["model"], "synthetic-proxy");
        assert!(body["messages"][0]["content"].is_string());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reservation_declines_missing_unknown_and_invalid_intents_before_work() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let revision = harness.revision();
    let journal = || with_store(harness.state(), |store| Ok(generation_journal(store))).unwrap();
    let before = journal();
    for (intent, name) in [
        (None, "sendMode"),
        (Some(json!({})), "sendMode"),
        (Some(json!({ "kind": "future", "usedContinueTokens": "future format", "extra": true })), "sendMode"),
    ] {
        let mut request = harness.reserve_request();
        if let Some(intent) = intent { request["intent"] = intent; }
        else { request.as_object_mut().unwrap().remove("intent"); }
        if name == "sendMode" { request["expectedRevision"] = json!(revision + 100); }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        assert_eq!(serde_json::to_value(reservation).unwrap(), json!({ "unsupported": name }));
    }
    for used in [json!(-1), json!(1.5), json!("3"), json!(9_007_199_254_740_993u64)] {
        let mut request = harness.reserve_request();
        request["intent"] = json!({ "kind": "continue", "usedContinueTokens": used });
        request["expectedRevision"] = json!(revision + 100);
        let result = harness.reserve_request_value(request).await;
        assert!(matches!(result, Err(crate::persistent_store::StoreError::Validation { ref message })
            if message == "native-generation:invalid:intent"), "{result:?}");
    }
    assert_eq!(journal(), before);
    assert_eq!(harness.revision(), revision);
    assert_eq!(harness.status(&ticket).await.phase, Phase::Reserved);
    assert_eq!(server.requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_continue_replaces_the_fenced_tail_and_never_appends() {
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-continue.json")).unwrap();
    let seed = fixture();
    // `overflow`: the automatic Continue count passes the native limit after the commit, which fails the run.
    for (windowed, stop, compatible, overflow) in [(false, false, false, false), (true, false, false, false), (true, true, false, false),
        (false, false, true, false), (false, false, false, true)] {
        let (suffix, output) = if windowed {
            let name = seed["character"]["name"].as_str().unwrap();
            (json!(" continued for {{char}}.  "), json!(format!("Synthetic partial reply: continued for {name}.")))
        } else { (capture["reply"].clone(), capture["output"].clone()) };
        let response = if compatible { json!({"choices":[{"message":{"role":"assistant","content":suffix}}]}).to_string() }
            else { reply(suffix) };
        let server = serve("200 OK", &response, true).await;
        let mut messages = capture["messages"].clone();
        if windowed { messages[1]["disabled"] = json!("allBefore"); }
        let harness = if compatible {
            let mut root = seed["root"].clone();
            root["customTokenizer"] = json!("tik");
            root["ttsAutoSpeech"] = json!(true);
            let mut preset = seed["preset"].clone();
            preset["aiModel"] = json!("reverse_proxy");
            preset["proxyRequestModel"] = json!("custom");
            preset["customProxyRequestModel"] = json!("synthetic-continue");
            preset["forceReplaceUrl"] = json!(format!("{}/v1/chat/completions", server.origin));
            let mut conversation = seed["conversation"].clone();
            conversation["message"] = messages;
            let mut character = seed["character"].clone();
            character["chats"] = json!([conversation]);
            setup_database(root, preset, character)
        } else { setup(&server.origin, json!({"ttsAutoSpeech":true,"autoContinueMinTokens":if overflow { 1e300 } else { 0.0 }}), Some(messages)) };
        let before = harness.messages();
        let original = before.last().unwrap();
        let mut request = harness.reserve_request();
        request["intent"] = json!({ "kind": "continue", "usedContinueTokens": 9_007_199_254_740_992u64 });
        if windowed { request["historyWindow"] = json!({ "multiplier": 2.0 }); }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
        assert!(harness.status(&ticket).await.continued_message_id.is_none());
        harness.execute(&ticket).await;
        server.requested(1).await;
        let issued = harness.issued(&ticket).await;
        assert_eq!(issued.continued_message_id.as_deref(), original["chatId"].as_str());
        assert_eq!(harness.messages(), before);
        let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        let prompt = body["messages"].as_array().unwrap();
        let expected_tail = [
            json!({ "role": "user", "content": before[before.len() - 2]["data"] }),
            json!({ "role": "assistant", "content": original["data"] }),
            json!({ "role": "system", "content": seed["preset"]["globalNote"] }),
            json!({ "role": "system", "content": seed["conversation"]["note"] }),
        ];
        if compatible {
            assert_eq!(body["model"], "synthetic-continue");
            assert_eq!(body["stream"], false);
            let notes = format!("{}\n\n{}\n\n[Continue the last response]",
                seed["preset"]["globalNote"].as_str().unwrap(), seed["conversation"]["note"].as_str().unwrap());
            assert!(prompt.ends_with(&[expected_tail[0].clone(), expected_tail[1].clone(), json!({"role":"system","content":notes})]), "{prompt:?}");
        } else {
            assert!(prompt.ends_with(&expected_tail), "windowed={windowed}, stop={stop}: {prompt:?}");
            assert!(!prompt.iter().any(|row| row["content"] == "[Continue the last response]"));
        }
        if windowed { assert!(!prompt.iter().any(|row| row["content"] == before[0]["data"])); }
        let revision = harness.revision();
        if stop {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            server.closed_by_client(1).await;
        } else { server.release(); }
        let settled = harness.settled(&ticket).await;
        let rows = harness.messages();
        let proof = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
        assert_eq!(settled.continued_message_id, issued.continued_message_id);
        assert_eq!(server.requests(), 1);
        if stop {
            assert_eq!(settled.phase, Phase::Cancelled);
            assert_eq!(settled.checkpoint.0, 0);
            assert!(proof.receipts.output.is_none());
            assert_eq!(harness.revision(), revision);
            assert_eq!(rows, before);
        } else {
            assert_eq!((settled.phase.clone(), settled.failure.as_ref().map(|failure| (failure.category.as_str(), failure.field.as_deref()))),
                if overflow { (Phase::Failed, Some(("limit", Some("continue-tokens")))) } else { (Phase::Completed, None) });
            assert_eq!(settled.checkpoint.0, 1);
            assert!(proof.receipts.output.is_some());
            assert_eq!(proof.output_message_id.as_deref(), Some(settled.message_id.as_str()));
            assert_eq!(harness.revision(), revision + 1);
            assert_eq!(rows.len(), before.len());
            assert_eq!(rows[..rows.len() - 1], before[..before.len() - 1]);
            let saved = rows.last().unwrap();
            assert_eq!(saved["data"], output);
            // TS speaks the continued message's whole text, not the reply alone.
            assert_eq!(serde_json::to_value(&settled).unwrap()["speech"], json!([{"text": output, "streamed": false}]));
            assert_eq!(saved["chatId"], settled.message_id);
            assert_eq!(saved["generationInfo"]["generationId"], settled.message_id);
            assert_eq!(saved["futureMessage"], original["futureMessage"]);
        }
        assert_eq!(harness.execute(&ticket).await.phase, settled.phase);
        assert_eq!(server.requests(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_api_continue_declines_unsupported_targets_and_modes_before_writes() {
    let seed = fixture();
    let server = serve("200 OK", "", false).await;
    for (model, format, role, text, streaming, auto, reason) in [
        ("reverse_proxy", 0, "user", "question", false, false, "sendMode.continue"),
        ("reverse_proxy", 0, "char", "", false, false, "sendMode.continue"),
        ("reverse_proxy", 0, "char", "answer", true, false, "useStreaming"),
        ("reverse_proxy", 0, "char", "answer", false, true, "autoContinueChat"),
        ("reverse_proxy", 2, "char", "answer", false, false, "sendMode.continue"),
        ("gpt4o", 0, "char", "answer", false, false, "sendMode.continue"),
    ] {
        let mut root = seed["root"].clone();
        root["useStreaming"] = json!(streaming);
        root["autoContinueChat"] = json!(auto);
        root["customTokenizer"] = json!("tik");
        let mut preset = seed["preset"].clone();
        preset["aiModel"] = json!(model);
        preset["customAPIFormat"] = json!(format);
        preset["forceReplaceUrl"] = json!(format!("{}/v1/chat/completions", server.origin));
        let mut conversation = seed["conversation"].clone();
        conversation["message"] = json!([{"role":role, "data":text, "chatId":"target"}]);
        let mut character = seed["character"].clone();
        character["chats"] = json!([conversation]);
        let harness = setup_database(root, preset, character);
        let revision = harness.revision();
        let before = harness.messages();
        let mut request = harness.reserve_request();
        request["intent"] = json!({"kind":"continue"});
        assert_eq!(harness.reserve_request_value(request).await.unwrap(), Reservation::Unsupported { unsupported:reason.into() });
        assert!(harness.active().await.is_empty());
        assert_eq!(harness.revision(), revision);
        assert_eq!(harness.messages(), before);
    }
    assert_eq!(server.requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the actual TS manual Continue capture"]
async fn manual_compatible_continue_matches_the_ts_wire_and_reopened_storage() {
    let path = std::env::var_os("RISUNEST_COMPATIBLE_CONTINUE_ORACLE").expect("fresh manual Continue capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    for required in ["manual-continue", "manual-continue-ordered", "manual-continue-stop"] {
        assert!(cases.iter().any(|case| case["id"] == required), "{required}");
    }
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let db = &result["database"];
        let stop = result["aborted"] == 1;
        let server = serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":" Additional text."}}]}"#, true).await;
        let mut root = db["root"].clone();
        let mut preset = db["preset"].clone();
        for url in [&mut root["forceReplaceUrl"], &mut preset["forceReplaceUrl"]] {
            *url = json!(url.as_str().unwrap().replace("{origin}", &server.origin));
        }
        let harness = setup_database(root, preset, db["character"].clone());
        let before = &result["stored"]["before"];
        assert_eq!(json!(harness.messages()), *before, "{id}");
        let mut request = harness.reserve_request();
        request["intent"] = json!({"kind":"continue"});
        let reserved = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reserved else { panic!("{id}: {reserved:?}") };
        harness.execute(&ticket).await;
        server.requested(1).await;
        assert_eq!(server.bodies()[0], result["wire"]["body"].as_str().unwrap().as_bytes(), "{id}");
        assert_eq!(json!(harness.messages()), *before, "{id}");
        if stop {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            server.closed_by_client(1).await;
        } else { server.release(); }
        let settled = harness.settled(&ticket).await;
        assert_eq!(settled.phase, if stop { Phase::Cancelled } else { Phase::Completed }, "{id}");
        assert_eq!(server.requests(), 1, "{id}");
        let proof = commands::proof(harness.handle(), ticket, None).await.unwrap();
        assert_eq!(proof.receipts.output.is_some(), !stop, "{id}");
        let Harness { app, _directory } = harness;
        drop(app);
        let store = PersistentStore::open(_directory.path()).unwrap();
        let mut actual = store.read_conversation("character", "conversation", None).unwrap().unwrap().value["message"].clone();
        let expected = &result["stored"]["after"];
        if !stop {
            let observed = actual.as_array_mut().unwrap().last_mut().unwrap();
            let saved = expected.as_array().unwrap().last().unwrap();
            assert_eq!(observed["chatId"], settled.message_id, "{id}");
            assert_eq!(observed["generationInfo"]["generationId"], observed["chatId"], "{id}");
            assert_ne!(observed["chatId"], before.as_array().unwrap().last().unwrap()["chatId"], "{id}");
            assert!(observed["time"].is_u64(), "{id}");
            observed["chatId"] = saved["chatId"].clone();
            observed["generationInfo"]["generationId"] = saved["generationInfo"]["generationId"].clone();
            observed["time"] = saved["time"].clone();
            let timing = observed["generationInfo"]["stageTiming"].as_object_mut().unwrap();
            for (stage, duration) in timing {
                assert!(duration.is_u64(), "{id}: {stage}");
                *duration = saved["generationInfo"]["stageTiming"][stage.as_str()].clone();
            }
        }
        assert_eq!(actual, *expected, "{id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_continue_uses_the_semantic_result_and_advertises_only_a_committed_follow_up() {
    let semantic = "Short.";
    let displayed = "A much longer reply was written by the output trigger.";
    let count = crate::native_tokenizer::count_generation_text(
        risunest_tokenizer::tiktoken::Encoding::Cl100kBase, semantic).unwrap();
    let server = serve("200 OK", &reply(json!(semantic)), true).await;
    let harness = setup_character(&server.origin, json!({"autoContinueMinTokens":count + 1}), None, json!({
        "lowLevelAccess":true,
        "triggerscript":[{"type":"output","conditions":[],"effect":[
            {"type":"v2ModifyChat","index":"3","indexType":"value","value":displayed,"valueType":"value","indent":0},
            {"type":"v2SendAIprompt","indent":0}
        ]}]
    }));
    let before = harness.messages();
    assert_eq!(before.len(), 3);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    server.requested(1).await;
    let issued = harness.issued(&ticket).await;
    assert!(issued.follow_up.is_none() && !issued.resend_chat);
    assert_eq!(harness.messages(), before);
    server.release();
    let settled = harness.settled(&ticket).await;
    assert_eq!(settled.phase, Phase::Completed);
    assert_eq!(settled.output, RouteOutput::Committed);
    assert_eq!(harness.messages().last().unwrap()["data"], displayed);
    // The page rechecks Auto Continue first and may still need the trigger's resend if the setting changed.
    let status = serde_json::to_value(&settled).unwrap();
    assert_eq!(status["resendChat"], true);
    assert_eq!(status["followUp"],
        json!({"kind":"continue","usedContinueTokens":count,"unfinished":false}));
    assert_eq!(harness.execute(&ticket).await.follow_up, settled.follow_up);
    assert_eq!(server.requests(), 1);
}

fn failing_output_trigger() -> Value {
    json!([{"type":"output","conditions":[],"effect":[
        {"type":"v2SendAIprompt","indent":0},
        {"type":"v2GetLastMessage","outputVar":"triggerSaw","indent":0},
        {"type":"v2ModifyChat","index":"{{lastmessageid}}","indexType":"value","value":"Tentative trigger edit.","valueType":"value","indent":0},
        {"type":"extractRegex","value":"{{getvar::triggerSaw}}","regex":"^matches only$","flags":"","result":"$0","inputVar":"neverWritten"}
    ]}])
}

async fn reserve_multiple_choices(server: &loopback::Server, streamed: bool, trigger: bool, plugin: bool) -> (Harness, Ticket) {
    let mut card = fixture();
    card["root"]["ttsAutoSpeech"] = json!(!trigger);
    card["character"]["customscript"] = json!([{"type":"editoutput","in":"choice","out":"pick","flag":"g","ableFlag":true}]);
    if trigger {
        card["character"]["lowLevelAccess"] = json!(true);
        card["character"]["triggerscript"] = failing_output_trigger();
    } else if plugin {
        let mut triggers = prefix_trigger()["triggerscript"].take();
        triggers.as_array_mut().unwrap().push(json!({"type":"output","conditions":[],"effect":[{
            "type":"v2ModifyChat","index":"0","indexType":"value","value":"Updated question.","valueType":"value","indent":0
        }]}));
        card["character"]["triggerscript"] = triggers;
    }
    reserve_choices_for_card(server, streamed, plugin, card).await
}

async fn reserve_choices_for_card(server: &loopback::Server, streamed: bool, plugin: bool, mut card: Value) -> (Harness, Ticket) {
    card["root"]["openAIKey"] = json!("synthetic-multiple-choices-key");
    card["root"]["useStreaming"] = json!(streamed);
    card["root"]["removeIncompleteResponse"] = json!(streamed);
    card["root"]["genTime"] = json!(2);
    card["preset"]["aiModel"] = json!("gpt-5.5");
    card["conversation"]["message"] = card["messages"].clone();
    card["character"]["chats"] = json!([card["conversation"]]);
    let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
    harness.app.manage(commands::OpenAiTestUrl(format!("{}/v1/chat/completions", server.origin)));
    let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
        "plugins":{"settled":true,"editProcess":0,"editOutput":u32::from(plugin),"replacerBeforeRequest":0,
            "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0}});
    let reservation = harness.reservation_with_host(host).await;
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{streamed} {plugin}: {reservation:?}") };
    (harness, ticket)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_choices_commit_output_trigger_resend_without_a_reply() {
    for messages in [json!([{"role":"user","chatId":"prior","data":"Question."}]), json!([])] {
        let server = serve("200 OK", r#"{"choices":[]}"#, false).await;
        let mut card = fixture();
        card["messages"] = messages.clone();
        card["root"]["ttsAutoSpeech"] = json!(true);
        card["character"]["lowLevelAccess"] = json!(true);
        card["character"]["triggerscript"] = json!([{"type":"output","conditions":[],"effect":[
            {"type":"setvar","operator":"=","var":"seen","value":"yes"},
            {"type":"sendAIprompt"}
        ]}]);
        let (harness, ticket) = reserve_choices_for_card(&server, false, false, card).await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase.clone(), status.output), (Phase::Completed, RouteOutput::EmptyChoices), "{status:?}");
        assert!(status.speech.is_empty());
        let stored = harness.conversation();
        assert_eq!(stored["message"], messages);
        assert_eq!(stored["scriptstate"]["$seen"], "yes");
        assert!(status.resend_chat);
    }
}

async fn buffered_choices() -> loopback::Server {
    serve("200 OK", &json!({"choices":[{"index":0,"message":{"role":"assistant","content":"First choice."}},
        {"index":1,"message":{"role":"assistant","content":"Other choice."}}]}).to_string(), false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_speech_keeps_all_processed_choices_even_if_the_trigger_fails() {
    for trigger in [false, true] {
        let server = buffered_choices().await;
        let (harness, ticket) = reserve_multiple_choices(&server, false, trigger, false).await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, if trigger { Phase::Failed } else { Phase::Completed }, "{trigger}: {status:?}");
        assert_eq!(status.output, RouteOutput::Committed);
        if trigger { assert_eq!(status.failure.as_ref().unwrap().field.as_deref(), Some("trigger-extract-null")); }
        assert_eq!(harness.messages().last().unwrap()["data"], "First pick.");
        assert_eq!(serde_json::to_value(&status).unwrap()["speech"],
            json!([{"text":"First pick.","streamed":false},{"text":"Other pick.","streamed":false}]), "{trigger}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_speech_excludes_the_choice_whose_output_hook_failed() {
    assert_second_choice(Phase::Failed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multigen_checkpoint_keeps_the_first_choice_on_stop_and_finalizes_the_same_row_on_success() {
    assert_second_choice(Phase::Cancelled).await;
    assert_second_choice(Phase::Completed).await;
}

async fn assert_second_choice(outcome: Phase) {
    use super::host_port::HostExchange;
    let server = buffered_choices().await;
    let (harness, ticket) = reserve_multiple_choices(&server, false, false, true).await;
    let before = harness.messages();
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
    let answer = |id, reply: Value| serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
    let execute = spawn_execute(&harness, &ticket);
    let first = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = first else { panic!("expected first hook, got {first:?}") };
    assert_eq!(serde_json::to_value(&first).unwrap()["call"]["text"], "First choice.");
    assert_eq!(harness.messages(), before);
    let second = exchange(Some(id), Some(answer(id, json!({"ok":true}))), Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = second else { panic!("expected second hook, got {second:?}") };
    let call = &serde_json::to_value(&second).unwrap()["call"];
    let issued = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
    let checkpoint = harness.messages();
    let prefix = harness.conversation()["scriptstate"]["$ownedPrefix"].clone();
    if outcome == Phase::Cancelled {
        commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        let seen = exchange(Some(id), None, Some(25_000)).await.unwrap();
        assert!(matches!(seen, HostExchange::Cancelled { .. }), "Stop must release the held hook: {seen:?}");
    } else {
        let reply = if outcome == Phase::Failed { json!({"ok":false,"message":"Synthetic failure."}) } else { json!({"ok":true}) };
        exchange(Some(id), Some(answer(id, reply)), None).await.unwrap();
    }
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(call["text"], "Other choice.");
    assert_eq!(call["processedChoice"], "First pick.");

    assert_eq!(checkpoint.len(), before.len() + 1);
    assert_eq!(&checkpoint[..before.len()], before.as_slice());
    let row = checkpoint.last().unwrap();
    assert_eq!(row["data"], "First pick.");
    assert!(row.get("responseVariants").is_none());
    assert_eq!(issued.at, "issued");
    assert_eq!(issued.output_message_id.as_deref(), row["chatId"].as_str());
    assert_eq!(serde_json::to_value(&issued).unwrap()["receipts"]["output"]["sourceSequence"], "1");
    assert_eq!(prefix, "kept");
    assert_eq!(status.phase, outcome, "{status:?}");
    assert_eq!(status.output, RouteOutput::Committed);
    assert_eq!(server.requests(), 1);
    let proof = commands::proof(harness.handle(), ticket, None).await.unwrap();
    assert_eq!(proof.output_message_id, issued.output_message_id);
    let saved = harness.conversation();
    assert_eq!(saved["scriptstate"]["$ownedPrefix"], "kept");
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(rows.len(), checkpoint.len());
    let stored = rows.last().unwrap();
    assert_eq!(stored["chatId"], row["chatId"]);
    let mut speech = vec![json!({"text":"First pick.","streamed":false})];
    if outcome == Phase::Cancelled {
        assert_eq!(status.cancel_decision, Some(CancelReason::User));
        assert_eq!(proof.receipts.output, issued.receipts.output);
        assert_eq!(rows, &checkpoint);
    } else {
        assert_eq!(serde_json::to_value(&proof).unwrap()["receipts"]["output"]["sourceSequence"], "2");
        if outcome == Phase::Failed {
            assert_eq!(status.failure.as_ref().unwrap().field.as_deref(), Some("thrown"));
            assert_eq!(stored["data"], "Other choice.");
            assert!(stored.get("responseVariants").is_none());
            assert_eq!(&rows[..before.len()], before.as_slice());
        } else {
            assert_eq!(rows[0]["data"], "Updated question.");
            assert_eq!(stored["data"], "First pick.");
            let candidates = &stored["responseVariants"]["candidates"];
            assert_eq!(candidates[0]["messages"][0]["data"], "First pick.");
            assert_eq!(candidates[1]["messages"][0]["data"], "Other pick.");
            speech.push(json!({"text":"Other pick.","streamed":false}));
        }
    }
    assert_eq!(serde_json::to_value(&status).unwrap()["speech"], json!(speech));
    let Harness { app, _directory } = harness;
    drop(app);
    let store = PersistentStore::open(_directory.path()).unwrap();
    assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value, saved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_speech_reports_only_the_final_first_choice_of_a_stream() {
    // Choice 1 arrives first. The final snapshot of choice 0 is trimmed before scripts run.
    let frames = [(1, "Other choice."), (0, "First "), (0, "choice. unfinished")];
    let body = frames.iter().map(|(index, text)| format!("data: {}\n\n", json!({"choices":[{"index":index,"delta":{"content":text}}]})))
        .collect::<String>() + "data: [DONE]\n\n";
    let server = serve("200 OK", &body, false).await;
    let (harness, ticket) = reserve_multiple_choices(&server, true, false, false).await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{status:?}");
    assert_eq!(harness.messages().last().unwrap()["data"], "First pick.");
    assert_eq!(serde_json::to_value(&status).unwrap()["speech"], json!([{"text":"First choice. ","streamed":true}]));
}

// TS speaks the stage's result, not the stored row: a buffered reply after its scripts and before its output trigger,
// a stream's raw final snapshot. The status carries it whatever Auto Speech is, which the page reads when it would speak,
// and with a reply that a later failure keeps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn igp_publishes_the_committed_primary_before_dispatch_and_does_not_replay_on_renderer_loss() {
    use super::host_port::HostExchange;
    let primary = "Moon 🌙.";
    for (streamed, lost) in [(false, false), (true, false), (false, true)] {
        let server = serve("200 OK", &(reply(json!(primary)) + "\n"), false).await;
        let harness = setup(&server.origin, json!({"useStreaming":streamed,"ttsAutoSpeech":true,
            "igpPrompt":"<|im_start|>user {{lastmessage}}","subModel":"ollama-hosted"}), None);
        let Reservation::Ticket { ticket, page_calls: true, .. } = harness.reservation_with_host(page_host(true)).await
            else { panic!("the initiating page must receive the primary output"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
        let execute = spawn_execute(&harness, &ticket);
        let call = exchange(None, None, Some(25_000)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { panic!("no primary call: {call:?}"); };
        let first = harness.status(&ticket).await;
        assert_eq!((first.phase, first.output, server.requests()), (Phase::Running, RouteOutput::Committed, 1));
        assert_eq!(serde_json::to_value(&call).unwrap()["call"], json!({"kind":"igpPrimary","messageId":first.message_id,
            "outputHash":risunest_sync_wire::hash(primary.as_bytes())}));
        assert_eq!(serde_json::to_value(&first.speech).unwrap(), json!([{"text":primary,"streamed":streamed}]));
        assert_eq!(harness.messages().last().unwrap()["data"], primary);
        if lost {
            commands::host_exchange(harness.handle(), ticket.clone(), uuid::Uuid::new_v4().to_string(), false, None, None, None).await.unwrap();
        } else {
            let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
            exchange(Some(id), Some(answer), None).await.unwrap();
        }
        let _ = bounded(execute).await.unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, if lost { Phase::Failed } else { Phase::Completed }, "{status:?}");
        assert_eq!(harness.messages().last().unwrap()["data"], primary.repeat(if lost { 1 } else { 2 }));
        assert_eq!(harness.execute(&ticket).await.phase, status.phase);
        assert_eq!(server.requests(), if lost { 1 } else { 2 });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_speech_reports_the_text_typescript_speaks_with_the_committed_reply() {
    let script = json!([{"type":"editoutput","in":"Raw","out":"Scripted","flag":"g","ableFlag":true}]);
    let trigger = json!([{"type":"output","conditions":[],"effect":[{
        "type":"v2ModifyChat","index":"3","indexType":"value","value":"Stored by the trigger.","valueType":"value","indent":0
    }]}]);
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 },
        "regexExcluded": false, "plugins": { "settled": true, "editProcess": 0, "editOutput": 0,
            "replacerBeforeRequest": 0, "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 } });
    for (streamed, speech, stored, spoken) in [
        (false, true, "Stored by the trigger.", Some("Scripted reply.")),
        (true, true, "Scripted reply.", Some("Raw reply.")),
        (false, false, "Stored by the trigger.", Some("Scripted reply.")),
    ] {
        let server = serve("200 OK", &(reply(json!("Raw reply.")) + "\n"), false).await;
        let character = if streamed { json!({"customscript":script}) } else { json!({"customscript":script,"triggerscript":trigger}) };
        let root = json!({"useStreaming":streamed,"ttsAutoSpeech":speech,"autoTranslate":true});
        let harness = setup_character(&server.origin, root, None, character);
        let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host.clone()).await else { panic!("{streamed}: not reserved") };
        harness.execute(&ticket).await;
        let settled = harness.settled(&ticket).await;
        assert_eq!((settled.phase.clone(), settled.output), (Phase::Completed, RouteOutput::Committed), "{streamed}");
        assert_eq!(harness.messages().last().unwrap()["data"], stored, "{streamed}");
        assert_eq!(serde_json::to_value(&settled).unwrap().get("speech"),
            spoken.map(|text| json!([{"text":text,"streamed":streamed}])).as_ref(), "{streamed}, {speech}");
    }

    // The output trigger fails after the reply's commit, as `output-trigger-failure-prefix` of the owner corpus does in TS:
    // a legacy extraction that matches nothing throws, and its tentative edit is not stored.
    let server = serve("200 OK", &(reply(json!("Raw reply.")) + "\n"), false).await;
    let harness = setup_character(&server.origin, json!({"ttsAutoSpeech":true}), None,
        json!({"customscript":script,"triggerscript":failing_output_trigger(),"lowLevelAccess":true}));
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("failing trigger: not reserved") };
    harness.execute(&ticket).await;
    let settled = harness.settled(&ticket).await;
    let failure = settled.failure.as_ref().map(|failure| (failure.category.as_str(), failure.field.as_deref()));
    assert_eq!((settled.phase.clone(), settled.output, failure), (Phase::Failed, RouteOutput::Committed, Some(("invalid", Some("trigger-extract-null")))));
    assert!(!settled.resend_chat);
    assert_eq!(harness.messages().last().unwrap()["data"], "Scripted reply.");
    assert_eq!(serde_json::to_value(&settled).unwrap()["speech"], json!([{"text":"Scripted reply.","streamed":false}]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_terminal_status_of_a_committed_reply_names_its_output_emotions() {
    let server = serve("200 OK", &reply(json!("I smile, then I cry.")), true).await;
    let harness = setup_character(&server.origin, json!({}), None, json!({
        "emotionImages":[["Happy","assets/happy.png"],["Sad","assets/sad.png"]],
        "customscript":[{"type":"editoutput","in":"cry","out":"@@emo Sad"},{"type":"editoutput","in":"smile","out":"@@emo Happy"}]
    }));
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false });
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("the send should reserve") };
    harness.execute(&ticket).await;
    server.requested(1).await;
    assert_eq!(serde_json::to_value(harness.issued(&ticket).await).unwrap().get("emotions"), None);
    server.release();
    let settled = harness.settled(&ticket).await;
    assert_eq!((settled.phase.clone(), settled.output), (Phase::Completed, RouteOutput::Committed));
    assert_eq!(serde_json::to_value(&settled).unwrap()["emotions"], json!(["Sad", "Happy"]));
    assert_eq!(harness.execute(&ticket).await.emotions, settled.emotions);
    assert_eq!(harness.messages().last().unwrap()["data"], "I smile, then I cry.");
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_declines_an_unserved_disabled_base_at_reservation_or_in_the_run() {
    let server = serve("200 OK", &reply(json!(" continued.")), false).await;
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-continue.json")).unwrap();
    let edit_tail = |value: &str| json!({
        "defaultVariables": format!("continueBase={value}"),
        "triggerscript":[{"type":"start","conditions":[],"effect":[
            {"type":"v2ModifyChat","index":"2","indexType":"value","value":"continueBase","valueType":"var","indent":0},
            {"type":"v2CutChat","start":"0","startType":"value","end":"3","endType":"value","indent":0}
        ]}]
    });
    let mut messages = capture["messages"].clone();
    messages[3]["disabled"] = json!(true);
    messages[3]["data"] = json!("{{screenwidth}}");
    let harness = setup_character(&server.origin, json!({}), Some(messages.clone()), json!({}));
    let revision = harness.revision();
    let mut request = harness.reserve_request();
    request["intent"] = json!({ "kind": "continue" });
    let refused = harness.reserve_request_value(request).await.unwrap();
    assert_eq!(refused, Reservation::Unsupported { unsupported: "continue.base".into() });
    assert!(harness.active().await.is_empty());
    assert_eq!(harness.revision(), revision);
    assert_eq!(harness.messages(), *messages.as_array().unwrap());

    // The start trigger injects the macro into the row it exposes as the base: the run fails the send there, keeping
    // the trigger's edits.
    let mut messages = capture["messages"].clone();
    messages[2]["disabled"] = json!(true);
    let harness = setup_character(&server.origin, json!({}), Some(messages.clone()), edit_tail("{{screenwidth}}"));
    let before = harness.messages();
    let mut request = harness.reserve_request();
    request["intent"] = json!({ "kind": "continue" });
    let reservation = harness.reserve_request_value(request).await.unwrap();
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    harness.execute(&ticket).await;
    let settled = harness.settled(&ticket).await;
    assert_eq!((settled.phase.clone(), settled.dispatch.clone(), settled.failure.clone().map(|failure| (failure.category, failure.field))),
        (Phase::Failed, RouteDispatch::None, Some(("unsupported".into(), Some("continue.base".into())))));
    let rows = harness.messages();
    assert_eq!((rows.len(), &rows[..2], &rows[2]["data"]), (before.len() - 1, &before[..2], &json!("{{screenwidth}}")));
    assert_eq!(server.requests(), 0);

    let mut messages = capture["messages"].clone();
    messages[2]["disabled"] = json!(true);
    let harness = setup_character(&server.origin, json!({}), Some(messages), edit_tail("Changed during Start:"));
    let before = harness.messages();
    let mut request = harness.reserve_request();
    request["intent"] = json!({ "kind": "continue" });
    let reservation = harness.reserve_request_value(request).await.unwrap();
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    harness.execute(&ticket).await;
    let settled = harness.settled(&ticket).await;
    assert_eq!(settled.phase, Phase::Completed);
    assert_eq!(settled.continued_message_id.as_deref(), before[2]["chatId"].as_str());
    let rows = harness.messages();
    assert_eq!(rows.len(), before.len() - 1);
    assert_eq!(rows[..2], before[..2]);
    assert_eq!(rows[2]["data"], "Changed during Start: continued.");
    assert_eq!(rows[2]["chatId"], settled.message_id);
    assert_eq!(server.requests(), 1);
}

// Local time reads the zone captured at reservation and carried through the journal; without it the run declines and
// the send fails before its request. Case mapping uses Rust tables.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reservation_host_capture_reaches_the_preparation() {
    let response = "{{screenwidth}}x{{screenheight}} {{metadata::version}} {{metadata::language}} {{metadata::browserlanguage}}";
    let server = serve("200 OK", &reply(json!(response)), false).await;
    let personas = json!([{ "id": "persona-a", "name": "Synthetic user", "personaPrompt": "Today is {{date}}. {{upper::\u{a7d3}}}", "note": "",
        "icon": "" }]);
    let harness = setup(&server.origin, json!({ "personas": personas }), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase.clone(), status.dispatch.clone(), status.failure.clone().map(|failure| (failure.category, failure.field))),
        (Phase::Failed, RouteDispatch::None, Some(("unsupported".into(), Some("cbs.local-time".into())))));
    assert_eq!(server.requests(), 0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let host = json!({ "timeZone": { "transitions": [[now - 86_400_000, 0]], "end": now + 86_400_000 }, "regexExcluded": false,
        "cbs": { "screenWidth": 390, "screenHeight": 844, "appVersion": "2.1.3", "language": "ko", "browserLanguage": "en-US" } });
    let ticket = match harness.reservation_with_host(host).await { Reservation::Ticket { ticket, .. } => ticket, other => panic!("not reserved: {other:?}") };
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase.clone(), status.failure.clone()), (Phase::Completed, None));
    assert_eq!(harness.messages().last().unwrap()["data"], "390x844 2.1.3 ko en-US");
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reservation_host_carries_the_plugin_report() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, json!({ "plugins": [{ "name": "synthetic", "enabled": true, "version": "3.0" }] }), None);
    let mut host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false });
    let refusal = json!({ "unsupported": "plugins" });
    assert_eq!(serde_json::to_value(harness.reservation_with_host(host.clone()).await).unwrap(), refusal);
    host["plugins"] = json!({ "settled": false, "editProcess": 0, "editOutput": 1, "replacerBeforeRequest": 0,
        "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 });
    assert_eq!(serde_json::to_value(harness.reservation_with_host(host.clone()).await).unwrap(), json!({ "unsupported": "plugins.starting" }));
    assert!(harness.active().await.is_empty());
    host["plugins"]["settled"] = json!(true);
    host["plugins"]["chatOutput"] = json!(1);
    assert!(matches!(harness.reservation_with_host(host).await, Reservation::Ticket { .. }));
    assert_eq!(server.requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_live_display_callbacks_decline_an_ordinary_stream() {
    let body = reply(json!("Synthetic stream reply.")) + "\n";
    for (streaming, deferred, recovered, plugin, lua, refusal) in [
        (true, false, false, 1, None, Some("plugins.editDisplay")),
        (true, false, false, 0, Some("listenEdit('editDisplay', function(id, value) return value end)"), Some("lua-display")),
        (true, false, false, 0, Some("editDisplayFuncs[1] = function(id, value) return value end"), Some("lua-display")),
        (true, false, false, 0, Some("listenEdit('editInput', function(id, value) return value end)"), None),
        (false, false, false, 1, Some("listenEdit('editDisplay', function(id, value) return value end)"), None),
        (true, false, true, 1, Some("listenEdit('editDisplay', function(id, value) return value end)"), None),
        (true, true, false, 1, Some("listenEdit('editDisplay', function(id, value) return value end)"), None),
    ] {
        let server = serve("200 OK", &body, true).await;
        let character = lua.map_or_else(|| json!({}), |code| json!({"triggerscript":[
            {"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}
        ]}));
        let harness = setup_character(&server.origin, json!({"useStreaming":streaming,"streamingDeferDisplayProcessing":deferred}), None, character);
        let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,"displayRecovery":recovered,
            "plugins":{"settled":true,"editProcess":0,"editOutput":0,"editDisplay":plugin,"replacerBeforeRequest":0,
                "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0}});
        let revision = harness.revision();
        let reserved = harness.reservation_with_host(host).await;
        assert_eq!(harness.revision(), revision);
        assert_eq!(server.requests(), 0);
        if let Some(unsupported) = refusal {
            assert_eq!(reserved, Reservation::Unsupported { unsupported: unsupported.into() });
            assert!(harness.active().await.is_empty());
            continue;
        }
        let Reservation::Ticket { ticket, .. } = reserved else { panic!("expected reservation: {reserved:?}"); };
        if !deferred {
            commands::cancel(harness.handle(), ticket, CancelReason::User).await.unwrap();
            continue;
        }
        with_store_mut(harness.state(), |store| store.commit(&crate::persistent_store::WorkingSetCommit {
            expected_revision: revision,
            root_mutations: Some(vec![crate::persistent_store::RootMutation::Set {
                key: "streamingDeferDisplayProcessing".into(), value: json!(false),
            }]), ..Default::default()
        })).unwrap();
        harness.execute(&ticket).await;
        let issued = harness.issued(&ticket).await;
        assert_eq!((&issued.phase, issued.dispatch, issued.streaming, issued.defer_streaming_display),
            (&Phase::Running, RouteDispatch::Issued, true, true));
        let time = issued.message_time.expect("active stream has the reserved message time");
        let wire = serde_json::to_value(&issued).unwrap();
        assert_eq!((&wire["deferStreamingDisplay"], &wire["messageTime"]), (&json!(true), &json!(time)));
        let status = harness.status(&ticket).await;
        assert!(status.defer_streaming_display);
        assert_eq!(status.message_time, Some(time));
        server.requested(1).await;
        server.release();
        assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
        let messages = harness.messages();
        assert_eq!(messages.last().unwrap()["data"], "Synthetic stream reply.");
        assert_eq!(messages.last().unwrap()["time"], time);
        assert_eq!(server.requests(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skipped_output_regex_reports_a_timeout_on_the_completed_ticket() {
    let server = serve("200 OK", &reply(json!("seed")), true).await;
    let mut card = fixture();
    card["root"]["ollamaURL"] = json!(server.origin);
    card["conversation"]["message"] = card["messages"].clone();
    card["conversation"]["scriptstate"]["$alts"] = json!("a|".repeat(514) + "seed");
    card["character"]["chats"] = json!([card["conversation"]]);
    card["character"]["customscript"] = json!([
        {"type":"editoutput","in":"{{getvar::alts}}","out":"bad","ableFlag":true,"flag":"gi<cbs>"},
        {"type":"editoutput","in":"seed","out":"grown","ableFlag":true,"flag":"g"}
    ]);
    let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false });
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("the send should reserve") };
    harness.execute(&ticket).await;
    server.requested(1).await;
    assert_eq!(serde_json::to_value(harness.issued(&ticket).await).unwrap().get("regexTimeoutNotice"), None);
    server.release();
    let settled = harness.settled(&ticket).await;
    assert_eq!((settled.phase.clone(), settled.output), (Phase::Completed, RouteOutput::Committed));
    assert_eq!(harness.messages().last().unwrap()["data"], "grown");
    assert_eq!(serde_json::to_value(&settled).unwrap()["regexTimeoutNotice"], true);
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_request_listener_error_is_a_notice_and_the_next_card_reaches_the_provider() {
    let body = reply(json!("{{getvar::requestLength}}"));
    let server = serve("200 OK", &body, true).await;
    let card = |source: &str| json!({"comment":"","type":"start","conditions":[],
        "effect":[{"type":"triggerlua","code":source}]});
    let character = json!({"triggerscript":[card(r#"
        listenEdit("editRequest", function(id, value)
            setChatVar(id, "failedListenerSeen", "yes")
            error("Synthetic request listener failure.")
        end)
    "#), card(r#"
        listenEdit("editRequest", function(id, value)
            setChatVar(id, "requestLength", tostring(#value))
            value[#value].content = value[#value].content .. " [lua after error]"
            return value
        end)
    "#)]});
    let harness = setup_character(&server.origin, json!({}), None, character);
    let revision = harness.revision();
    let initial = harness.conversation();
    let ticket = harness.reserve().await;
    assert_eq!(harness.revision(), revision);
    assert_eq!(harness.conversation(), initial);
    assert_eq!(server.requests(), 0);
    assert_eq!(serde_json::to_value(harness.status(&ticket).await).unwrap()["luaRequestNotice"], Value::Null);

    harness.execute(&ticket).await;
    server.requested(1).await;
    let issued = harness.issued(&ticket).await;
    assert_eq!((issued.phase.clone(), issued.dispatch, issued.output), (Phase::Running, RouteDispatch::Issued, RouteOutput::None));
    assert_eq!(serde_json::to_value(&issued).unwrap()["luaRequestNotice"], json!({"kind":"error"}));
    assert!(issued.failure.is_none());
    let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 10);
    assert_eq!(messages.last().unwrap()["content"], "Synthetic author note. [lua after error]");
    let before_reply = harness.conversation();
    assert_eq!(before_reply["scriptstate"], json!({"preserve":"value","$failedListenerSeen":"yes","$requestLength":"10"}));
    assert_eq!(before_reply["message"], initial["message"]);
    server.release();

    let completed = harness.settled(&ticket).await;
    assert_eq!((completed.phase, completed.output), (Phase::Completed, RouteOutput::Committed));
    assert!(completed.failure.is_none());
    let saved = harness.conversation();
    assert_eq!(saved["scriptstate"], before_reply["scriptstate"]);
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(&rows[..rows.len() - 1], initial["message"].as_array().unwrap().as_slice());
    assert_eq!(rows.last().unwrap()["data"], "10");
    assert_eq!(rows.last().unwrap()["chatId"], completed.message_id);
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_request_listeners_receive_scalar_history_memos_before_the_provider() {
    let code = r#"
        listenEdit("editRequest", function(id, value)
            for index, message in ipairs(value) do
                if message.memo == 42 then message.content = "[redacted numeric memo]" end
                if message.memo == true then message.content = "[redacted boolean memo]" end
            end
            return value
        end)
    "#;
    let body = reply(json!("Synthetic Lua memo reply."));
    let server = serve("200 OK", &body, false).await;
    let mut messages = fixture()["messages"].clone();
    messages[0]["chatId"] = json!(42);
    messages[1]["chatId"] = json!(true);
    let character = json!({"triggerscript":[{"comment":"","type":"start","conditions":[],
        "effect":[{"type":"triggerlua","code":code}]}]});
    let harness = setup_character(&server.origin, json!({}), Some(messages), character);
    let before = harness.conversation();
    let revision = harness.revision();
    let ticket = harness.reserve().await;
    assert_eq!(harness.revision(), revision);
    assert_eq!(harness.conversation(), before);
    assert_eq!(server.requests(), 0);
    harness.execute(&ticket).await;
    let completed = harness.settled(&ticket).await;
    assert_eq!((completed.phase, completed.output), (Phase::Completed, RouteOutput::Committed));
    assert_eq!(server.requests(), 1);
    let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    let messages = request["messages"].as_array().unwrap();
    assert!(messages.iter().any(|row| row["role"] == "user" && row["content"] == "[redacted numeric memo]"));
    assert!(messages.iter().any(|row| row["role"] == "assistant" && row["content"] == "[redacted boolean memo]"));
    assert!(!messages.iter().any(|row| row["content"] == "First question." || row["content"] == "First answer."));
    let stored = harness.messages();
    assert_eq!(&stored[..stored.len() - 1], before["message"].as_array().unwrap().as_slice());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_hooks_use_the_claimed_ticket_and_keep_the_provider_attempt_count() {
    for (stage, capture_field, kind, paid) in [
        ("replacer-before", "replacerBeforeRequest", "replacerBeforeRequest", 0),
        ("replacer-after", "replacerAfterRequest", "replacerAfterRequest", 1),
    ] {
        for outcome in ["unchanged", "thrown", "lost", "result", "stop"] {
            assert_request_hook_outcome(stage, capture_field, kind, paid, outcome).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_uses_the_before_request_hook_and_has_no_after_request_exchange() {
    use super::host_port::HostExchange;

    for before_request in [false, true] {
        let body = reply(json!("Synthetic stream reply.")) + "\n";
        let server = serve("200 OK", &body, true).await;
        let harness = setup(&server.origin, json!({ "useStreaming": true }), None);
        let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 },
            "regexExcluded": false, "plugins": { "settled": true, "editProcess": 0, "editOutput": 0,
                "replacerBeforeRequest": u32::from(before_request), "replacerAfterRequest": 1, "chatOutput": 1, "bodyIntercepters": 0 } });
        let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("stream should reserve"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, wait);
        if !before_request {
            assert!(matches!(exchange(None).await.unwrap(), HostExchange::Closed));
        }
        harness.execute(&ticket).await;
        let issued = harness.issued(&ticket).await;
        assert_eq!((issued.phase, issued.dispatch, issued.streaming), (Phase::Running, RouteDispatch::Issued, true));
        if before_request {
            let call = exchange(Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = call else { panic!("expected a before-request call: {call:?}"); };
            assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "replacerBeforeRequest");
            assert_eq!(server.requests(), 0);
            let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": r#"{"ok":true}"# })).unwrap();
            commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, Some(id), Some(answer), None).await.unwrap();
        }
        server.requested(1).await;
        let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(request["stream"], true);
        server.release();
        assert!(matches!(exchange(Some(25_000)).await.unwrap(), HostExchange::Closed));
        assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
        assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic stream reply.");
        assert_eq!(server.requests(), 1);
    }
}

async fn assert_request_hook_outcome(stage: &str, capture_field: &str, kind: &str, paid: usize, outcome: &str) {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let before = harness.messages();
    let mut host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 },
        "regexExcluded": false, "plugins": { "settled": true, "editProcess": 0, "editOutput": 0,
            "replacerBeforeRequest": 0, "replacerAfterRequest": 0, "chatOutput": 1, "bodyIntercepters": 0 } });
    host["plugins"][capture_field] = json!(1);
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("{kind} should reserve"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let execute = harness.execute(&ticket).await;
    assert_eq!(execute.phase, Phase::Running);
    let call = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000)).await.unwrap();
    let super::host_port::HostExchange::Call { id, .. } = call else { panic!("expected a plugin call: {call:?}"); };
    let wire = serde_json::to_value(&call).unwrap();
    assert_eq!(wire["call"]["kind"], kind);
    if paid != 0 { assert_eq!(wire["call"]["text"], "Synthetic response."); }
    assert_eq!(harness.issued(&ticket).await.dispatch, RouteDispatch::Issued);
    assert_eq!(server.requests(), paid);

    match outcome {
        "lost" => {
            let replacement = uuid::Uuid::new_v4().to_string();
            let _ = commands::host_exchange(harness.handle(), ticket.clone(), replacement, false, None, None, None).await.unwrap();
        }
        "stop" => { commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap(); }
        _ => {
            let text = match outcome {
                "unchanged" => r#"{"ok":true}"#,
                "thrown" => r#"{"ok":false,"message":"Synthetic failure verbatim."}"#,
                "result" => r#"{"ok":true,"value":null}"#,
                _ => unreachable!(),
            };
            let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": text })).unwrap();
            let _ = commands::host_exchange(harness.handle(), ticket.clone(), consumer, true, Some(id), Some(answer), None).await.unwrap();
        }
    }

    let status = harness.settled(&ticket).await;
    assert_eq!(status.dispatch, RouteDispatch::Issued, "{outcome}");
    if outcome == "unchanged" {
        assert_eq!(status.phase, Phase::Completed);
        assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
        assert_eq!(server.requests(), 1);
    } else {
        assert_eq!(harness.messages(), before, "{outcome}");
        assert_eq!(server.requests(), paid, "{stage}: {outcome}");
        if outcome == "stop" {
            assert_eq!(status.phase, Phase::Cancelled);
            assert!(status.failure.is_none());
        } else {
            assert_eq!(status.phase, Phase::Failed);
            let failure = status.failure.unwrap();
            assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()),
                ("plugin", Some(outcome), Some(stage)));
            assert_eq!(failure.sdk_message.as_deref(), match outcome {
                "thrown" => Some("Synthetic failure verbatim."),
                "lost" => Some("Plugin sandbox terminated"),
                _ => None,
            });
        }
    }
}

// `editprocess` handlers run while the send prepares: one call per call site, and a call that fails ends the send before
// its request with the failure the route shows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editprocess_calls_cross_the_host_port_while_the_send_prepares() {
    for outcome in ["unchanged", "edited", "thrown", "result", "lost", "limit", "stop"] {
        assert_editprocess_outcome(outcome).await;
    }
}

async fn assert_editprocess_outcome(outcome: &str) {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let before = harness.messages();
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 },
        "regexExcluded": false, "plugins": { "settled": true, "editProcess": 1, "editOutput": 0,
            "replacerBeforeRequest": 0, "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 } });
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("{outcome}: editprocess should reserve"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
    let execute = spawn_execute(&harness, &ticket);
    let mut texts = Vec::new();
    loop {
        let call = exchange(None, None, Some(25_000)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { assert!(matches!(call, HostExchange::Closed), "{outcome}: {call:?}"); break; };
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!((&wire["call"]["kind"], &wire["call"]["mode"]), (&json!("script"), &json!("editprocess")), "{outcome}");
        texts.push(wire["call"]["text"].as_str().unwrap().to_owned());
        assert_eq!((server.requests(), harness.status(&ticket).await.dispatch), (0, RouteDispatch::None), "{outcome}");
        let text = match (outcome, texts.len()) {
            ("lost", _) => {
                let replacement = uuid::Uuid::new_v4().to_string();
                commands::host_exchange(harness.handle(), ticket.clone(), replacement, false, None, None, None).await.unwrap();
                break;
            }
            ("stop", _) => {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
                let seen = exchange(Some(id), None, Some(25_000)).await.unwrap();
                assert!(matches!(seen, HostExchange::Cancelled { .. }), "Stop ends the wait at once: {seen:?}");
                break;
            }
            ("thrown", _) => r#"{"ok":false,"message":"Synthetic failure verbatim."}"#.to_owned(),
            ("result", _) => r#"{"ok":true,"value":false}"#.to_owned(),
            ("limit", _) => json!({ "ok": true, "value": "x".repeat(262_145) }).to_string(),
            ("edited", 1) => r#"{"ok":true,"value":"Edited greeting."}"#.to_owned(),
            _ => r#"{"ok":true}"#.to_owned(),
        };
        let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": text })).unwrap();
        exchange(Some(id), Some(answer), None).await.unwrap();
    }
    let _ = bounded(execute).await.unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(texts[0], fixture()["character"]["firstMessage"].as_str().unwrap(), "{outcome}");
    if matches!(outcome, "unchanged" | "edited") {
        // The greeting and the three history messages.
        assert_eq!(texts.len(), 4, "{outcome}");
        assert_eq!(status.phase, Phase::Completed, "{outcome}");
        assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
        let body = String::from_utf8(server.bodies().remove(0)).unwrap();
        assert_eq!((body.contains("Edited greeting."), body.contains(texts[0].as_str())), (outcome == "edited", outcome == "unchanged"), "{outcome}");
        return;
    }
    assert_eq!(texts.len(), 1, "{outcome}");
    assert_eq!((harness.messages(), server.requests(), status.dispatch), (before, 0, RouteDispatch::None), "{outcome}");
    if outcome == "stop" {
        assert_eq!((status.phase, status.preparation_error, status.cancel_decision), (Phase::Cancelled, None, Some(CancelReason::User)));
        assert!(status.failure.is_none());
        return;
    }
    assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(super::inputs::PreparationError::PluginFailed(outcome.into()))));
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()), ("plugin", Some(outcome), Some("preparation")));
    assert_eq!(failure.sdk_message.as_deref(), match outcome {
        "thrown" => Some("Synthetic failure verbatim."),
        "lost" => Some("Plugin sandbox terminated"),
        _ => None,
    }, "{outcome}");
}

// `editoutput` handlers run once on the trimmed buffered reply, however many there are. A call that fails stores the
// trimmed reply and fails the send with the failure the route shows; Stop ends the wait and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editoutput_calls_cross_the_host_port_after_the_reply() {
    for outcome in ["unchanged", "edited", "thrown", "result", "lost", "limit", "stop"] {
        assert_editoutput_outcome(outcome).await;
    }
}

async fn assert_editoutput_outcome(outcome: &str) {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("  Synthetic response.  ")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let before = harness.messages();
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 },
        "regexExcluded": false, "plugins": { "settled": true, "editProcess": 0, "editOutput": 2,
            "replacerBeforeRequest": 0, "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 } });
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("{outcome}: editoutput should reserve"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
    let execute = spawn_execute(&harness, &ticket);
    let call = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("{outcome}: expected an editoutput call: {call:?}"); };
    assert_eq!(serde_json::to_value(&call).unwrap()["call"], json!({ "kind": "script", "mode": "editoutput", "text": "Synthetic response." }));
    assert_eq!((server.requests(), harness.status(&ticket).await.dispatch), (1, RouteDispatch::Issued), "{outcome}");
    assert_eq!(harness.messages(), before, "{outcome}: the reply was stored before its handlers ran");
    match outcome {
        "lost" => {
            let replacement = uuid::Uuid::new_v4().to_string();
            commands::host_exchange(harness.handle(), ticket.clone(), replacement, false, None, None, None).await.unwrap();
        }
        "stop" => {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            let seen = exchange(Some(id), None, Some(25_000)).await.unwrap();
            assert!(matches!(seen, HostExchange::Cancelled { .. }), "Stop ends the wait at once: {seen:?}");
        }
        _ => {
            let text = match outcome {
                "unchanged" => r#"{"ok":true}"#.to_owned(),
                "edited" => r#"{"ok":true,"value":"Edited reply."}"#.to_owned(),
                "thrown" => r#"{"ok":false,"message":"Synthetic failure verbatim."}"#.to_owned(),
                "result" => r#"{"ok":true,"value":false}"#.to_owned(),
                "limit" => json!({ "ok": true, "value": "x".repeat(262_145) }).to_string(),
                _ => unreachable!(),
            };
            let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": text })).unwrap();
            exchange(Some(id), Some(answer), None).await.unwrap();
            // The chain ran in the one call.
            let next = exchange(None, None, Some(25_000)).await.unwrap();
            assert!(matches!(next, HostExchange::Closed), "{outcome}: {next:?}");
        }
    }
    let _ = bounded(execute).await.unwrap();
    let status = harness.settled(&ticket).await;
    let messages = harness.messages();
    if outcome == "stop" {
        assert_eq!((status.phase, status.cancel_decision, messages), (Phase::Cancelled, Some(CancelReason::User), before));
        assert!(status.failure.is_none());
        return;
    }
    assert_eq!((messages.len(), &messages[..before.len()]), (before.len() + 1, before.as_slice()), "{outcome}");
    let stored = messages.last().unwrap()["data"].as_str().unwrap();
    if matches!(outcome, "unchanged" | "edited") {
        assert_eq!((status.phase, stored), (Phase::Completed, if outcome == "edited" { "Edited reply." } else { "Synthetic response." }));
        assert!(status.failure.is_none(), "{outcome}");
        return;
    }
    // processOutput stores the trimmed reply before it rethrows.
    assert_eq!((status.phase, stored), (Phase::Failed, "Synthetic response."), "{outcome}");
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()), ("plugin", Some(outcome), Some("output")));
    assert_eq!(failure.sdk_message.as_deref(), match outcome {
        "thrown" => Some("Synthetic failure verbatim."),
        "lost" => Some("Plugin sandbox terminated"),
        _ => None,
    }, "{outcome}");
}

fn start_trigger(effects: Value) -> Value {
    json!({"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":effects}]})
}

fn llm_trigger(effects: Value) -> Value {
    let mut card = start_trigger(effects);
    card["lowLevelAccess"] = json!(true);
    card
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_llm_chains_modes_and_commits_provider_results_once() {
    use super::anthropic_transport::tests::completion;
    for fail in [false, true] {
        let main = serve("200 OK", &reply(json!("Main answer.")), false).await;
        let sub = if fail { serve("400 Bad Request", r#"{"error":{"message":"Synthetic rejection"}}"#, false).await }
            else { serve("200 OK", &completion("Sub answer.").to_string(), false).await };
        let data = fixture();
        let mut root = data["root"].clone();
        root["ollamaURL"] = json!(main.origin);
        root["autofillRequestUrl"] = json!(false);
        let mut preset = data["preset"].clone();
        preset["subModel"] = json!("reverse_proxy");
        preset["customAPIFormat"] = json!(2);
        preset["customProxyRequestModel"] = json!("synthetic-proxy");
        preset["forceReplaceUrl"] = json!(format!("{}/fixture/custom", sub.origin));
        let mut card = data["character"].clone();
        card["chats"] = json!([data["conversation"]]);
        card["chats"][0]["message"] = data["messages"].clone();
        card["lowLevelAccess"] = json!(true);
        card["triggerscript"] = start_trigger(json!([
            {"type":"runLLM","value":"<|im_start|>system\nBrief<|im_end|><|im_start|>user\nHello<|im_end|>","inputVar":"first"},
            {"type":"v2RunLLM","model":"submodel","value":"first","valueType":"var","outputVar":"second","indent":0}
        ]))["triggerscript"].clone();
        let harness = setup_database(root, preset, card);
        let ticket = harness.reserve().await;
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.dispatch), (Phase::Completed, RouteDispatch::Issued), "{:?}", status.failure);
        assert_eq!(harness.execute(&ticket).await.ticket, ticket);
        assert_eq!((main.requests(), sub.requests()), (2, 1));
        let first: Value = serde_json::from_slice(&main.bodies()[0]).unwrap();
        assert_eq!(first["messages"], json!([{"role":"system","content":"Brief"},{"role":"user","content":"Hello"}]));
        assert_eq!(first["stream"], false);
        let second: Value = serde_json::from_slice(&sub.bodies()[0]).unwrap();
        assert_eq!(second["model"], "synthetic-proxy");
        assert!(second["messages"].to_string().contains("Main answer."));
        assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$first":"Main answer.",
            "$second":if fail { "null" } else { "Sub answer." }}));
        assert_eq!(harness.messages().last().unwrap()["data"], "Main answer.");
    }
}

#[tokio::test]
async fn start_trigger_llm_throw_fails_once_and_keeps_provider_text_out_of_diagnostics() {
    let server = serve("500 Internal Server Error", r#"{"error":"Synthetic private response"}"#, false).await;
    let card = llm_trigger(json!([{"type":"runLLM","value":"Hello","inputVar":"answer"}]));
    let harness = setup_character(&server.origin, json!({}), None, card);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.dispatch), (Phase::Failed, RouteDispatch::None));
    assert_eq!(status.preparation_error, Some(super::inputs::PreparationError::Invalid("trigger-llm".into())));
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()), ("sdk", Some("Trigger model request failed")));
    assert!(harness.conversation()["scriptstate"]["$answer"].is_null());
    assert_eq!(harness.execute(&ticket).await.ticket, ticket);
    assert_eq!(server.requests(), 1);
}

// The primary request never starts on Stop. Only a hard cancellation interrupts a start trigger's own request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_llm_stop_and_duplicate_execute_during_stream() {
    for hard in [false, true] {
        let mut first = serde_json::from_str::<Value>(&reply(json!("First "))).unwrap();
        first["done"] = json!(false);
        let body = format!("{}\n{}\n", first, reply(json!("second.")));
        let server = serve("200 OK", &body, true).await;
        let follow = serve("200 OK", &super::anthropic_transport::tests::completion("Follow-up.").to_string(), false).await;
        let mut data = fixture();
        data["root"]["ollamaURL"] = json!(server.origin);
        data["root"]["useStreaming"] = json!(true);
        data["root"]["autofillRequestUrl"] = json!(false);
        data["preset"]["subModel"] = json!("reverse_proxy");
        data["preset"]["customAPIFormat"] = json!(2);
        data["preset"]["customProxyRequestModel"] = json!("synthetic-proxy");
        data["preset"]["forceReplaceUrl"] = json!(format!("{}/fixture/custom", follow.origin));
        let mut card = data["character"].clone();
        card["chats"] = json!([data["conversation"]]);
        card["chats"][0]["message"] = data["messages"].clone();
        card["lowLevelAccess"] = json!(true);
        card["triggerscript"] = start_trigger(json!([
            {"type":"v2RunLLM","model":"model","value":"Stream","valueType":"value","outputVar":"answer","streaming":true,"indent":0},
            {"type":"v2RunLLM","model":"submodel","value":"answer","valueType":"var","outputVar":"follow","indent":0}
        ]))["triggerscript"].clone();
        let harness = setup_database(data["root"].take(), data["preset"].take(), card);
        let messages = harness.messages();
        let ticket = harness.reserve().await;
        let execution = spawn_execute(&harness, &ticket);
        server.requested(1).await;
        let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(body["stream"], true);
        let duplicate = bounded(harness.execute(&ticket)).await;
        assert_eq!((duplicate.phase, duplicate.dispatch), (Phase::Running, RouteDispatch::None));
        if hard {
            abandon(execution).await;
            server.closed_by_client(1).await;
        } else {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!(follow.requests(), 0);
            server.release();
            bounded(execution).await.unwrap().unwrap();
            assert_eq!(follow.requests(), 1, "user Stop must allow the next trigger model request");
        }
        let status = harness.settled(&ticket).await;
        let reason = if hard { CancelReason::Lifecycle } else { CancelReason::User };
        assert_eq!((status.phase, status.cancel_decision, status.dispatch, server.requests()),
            (Phase::Cancelled, Some(reason), RouteDispatch::None, 1));
        assert_eq!(harness.messages(), messages);
        if hard {
            assert_eq!(follow.requests(), 0);
            assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value"}));
        } else {
            let second: Value = serde_json::from_slice(&follow.bodies()[0]).unwrap();
            assert!(second["messages"].to_string().contains("First second."));
            assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$answer":"First second.","$follow":"Follow-up."}));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_llm_cleared_bans_reach_the_buffered_main_request() {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("안녕")), true).await;
    let card = llm_trigger(json!([{"type":"runLLM","value":"First","inputVar":"answer"}]));
    let harness = setup_character(&server.origin, json!({"useStreaming":false,"banCharacterset":["Hang"]}), None, card);
    let ticket = harness.reserve().await;
    let consumer = uuid::Uuid::new_v4().to_string();
    let execution = spawn_execute(&harness, &ticket);
    server.requested(1).await;
    for bans in [vec!["Hangul".into(), "Latin".into()], vec![]] {
        let result = commands::update_preparation_bans(harness.handle(), ticket.clone(), consumer.clone(), bans).await.unwrap();
        assert!(matches!(result, HostExchange::Idle));
    }
    server.release_through(2);
    let status = tokio::select! {
        status = async { bounded(execution).await.unwrap().unwrap(); harness.settled(&ticket).await } => status,
        _ = server.requested(3) => panic!("the cleared ban was reapplied to a buffered reply"),
    };
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    assert_eq!(harness.conversation()["scriptstate"]["$answer"], "안녕");
    assert_eq!(harness.messages().last().unwrap()["data"], "안녕");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_llm_live_bans_after_stop() {
    use super::host_port::HostExchange;
    for lost in [false, true] {
        let server = serve("200 OK", &reply(json!("안녕")), true).await;
        let card = llm_trigger(json!([
            {"type":"runLLM","value":"First","inputVar":"answer"},
            {"type":"v2RunLLM","model":"model","value":"answer","valueType":"var","outputVar":"follow","indent":0}
        ]));
        let harness = setup_character(&server.origin, json!({"useStreaming":true,"banCharacterset":[]}), None, card);
        let messages = harness.messages();
        let ticket = harness.reserve().await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let update = |bans| commands::update_preparation_bans(harness.handle(), ticket.clone(), consumer.clone(), bans);
        let execution = spawn_execute(&harness, &ticket);
        server.requested(1).await;
        let first: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(first["stream"], false);
        commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        assert!(matches!(update(vec!["Hangul".into()]).await.unwrap(), HostExchange::Idle));
        if lost {
            let unknown: Ticket = serde_json::from_value(json!({"epoch":ticket.epoch,"sequence":"999"})).unwrap();
            assert!(commands::update_preparation_bans(harness.handle(), unknown, consumer.clone(), vec![]).await.is_err(),
                "unknown ticket changed the running preparation");
        } else {
            let other = setup(&server.origin, json!({}), None);
            assert!(commands::update_preparation_bans(other.handle(), ticket.clone(), consumer.clone(), vec![]).await.is_err(),
                "another library changed the ticket");
        }
        server.release_through(1);
        server.requested(2).await;
        let retry: Value = serde_json::from_slice(&server.bodies()[1]).unwrap();
        assert_eq!(retry["messages"], first["messages"], "live ban must retry the first buffered request");
        if lost {
            let result = commands::release_ban_updates(harness.handle(), ticket.clone(), consumer.clone()).await.unwrap();
            assert!(matches!(result, HostExchange::Closed));
            server.closed_by_client(1).await;
        } else {
            assert!(matches!(update(vec![]).await.unwrap(), HostExchange::Idle));
            server.release_through(2);
            server.requested(3).await;
            let follow: Value = serde_json::from_slice(&server.bodies()[2]).unwrap();
            assert_eq!(follow["messages"], json!([{"role":"user","content":"안녕"}]), "removal must allow the next trigger");
            server.release();
        }
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::User), RouteDispatch::None));
        assert_eq!(server.requests(), if lost { 2 } else { 3 });
        assert_eq!(harness.messages(), messages);
        let expected = if lost { json!({"preserve":"value"}) } else { json!({"preserve":"value","$answer":"안녕","$follow":"안녕"}) };
        assert_eq!(harness.conversation()["scriptstate"], expected);
        assert!(matches!(update(vec!["Hangul".into()]).await.unwrap(), HostExchange::Closed));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_llm_renderer_reset_without_ban_edits() {
    for stage in ["stopped", "running", "before-registration"] {
        let early = stage == "before-registration";
        let server = serve("200 OK", &reply(json!("")), !early).await;
        let card = llm_trigger(json!([
            {"type":"v2RunLLM","model":"submodel","value":"First","valueType":"value","outputVar":"answer","indent":0}
        ]));
        let harness = setup_character(&server.origin, json!({
            "subModel":"ollama-hosted","doNotChangeFallbackModels":true,
            "fallbackModels":{"submodel":["","ollama-hosted"]},"fallbackWhenBlankResponse":true
        }), None, card);
        let ticket = harness.reserve().await;
        let gate = early.then(|| commands::hold_segment(&ticket, 0, false));
        let execution = spawn_execute(&harness, &ticket);
        if let Some(gate) = &gate { bounded(gate.reached.notified()).await; } else { server.requested(1).await; }
        if stage == "stopped" { commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap(); }
        let control = (!early).then(|| preparation_control(&harness, &ticket));
        harness.state().reset_renderer_session().unwrap();
        // A poll wakes the supervisor and the next witnesses a full iteration after reset.
        let checked = commands::maintenance_checks(&ticket);
        bounded(async {
            while !control.as_ref().is_some_and(Cancellation::is_cancelled) && commands::maintenance_checks(&ticket) < checked + 2 {
                tokio::task::yield_now().await;
            }
        }).await;
        if let Some(gate) = gate { gate.release(false); }
        if let Some(control) = control {
            assert!(control.is_cancelled(), "renderer reset must abort a held start request without a ban edit");
            server.closed_by_client(1).await;
        }
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        let reason = if stage == "stopped" { CancelReason::User } else { CancelReason::Authority };
        assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(reason), RouteDispatch::None));
        assert_eq!(server.requests(), usize::from(!early), "reset must prevent further requests, including fallback and primary, at {stage}");
        assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value"}));
    }
}

#[tokio::test]
async fn start_trigger_llm_screens_reachable_modes_and_hooks_before_reservation() {
    let server = serve("200 OK", &reply(json!("Unused.")), false).await;
    let request = json!({"type":"v2RunLLM","model":"submodel","value":"Hi","valueType":"value","outputVar":"result","indent":0});
    let mut card = llm_trigger(json!([{"type":"v2RunTrigger","target":"child","indent":0}]));
    card["triggerscript"].as_array_mut().unwrap().push(json!({"type":"manual","comment":"child","conditions":[],"effect":[request]}));
    let mut plugins = page_host(false);
    plugins["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":1,
        "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0});
    let listener = json!({"id":"module","trigger":[{"type":"start","effect":[
        {"type":"triggerlua","code":"listenEdit('editRequest', function(id, value) return value end)"}]}]});
    for (settings, host, reason) in [
        (json!({"subModel":"unsupported-summary"}), page_host(false), "model"),
        (json!({"subModel":"ollama-hosted","modules":[listener],"enabledModules":["module"]}), page_host(false), "lua-edit-request"),
        (json!({"subModel":"ollama-hosted"}), plugins, "plugins"),
    ] {
        let harness = setup_character(&server.origin, settings, None, card.clone());
        let revision = harness.revision();
        assert_eq!(harness.reservation_with_host(host).await, Reservation::Unsupported { unsupported: reason.into() });
        assert!(harness.active().await.is_empty());
        assert_eq!(harness.revision(), revision);
    }
    card["lowLevelAccess"] = json!(false);
    let harness = setup_character(&server.origin, json!({"subModel":"unsupported-summary"}), None, card);
    assert!(matches!(harness.reservation().await, Reservation::Ticket { .. }));
}

fn ask_name() -> Value {
    json!({"type":"v2GetAlertInput","display":"name?","displayType":"value","outputVar":"name","indent":0})
}

fn page_host(page_calls: bool) -> Value {
    let mut host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false });
    if page_calls { host["pageCalls"] = json!(true); }
    host
}

// A start trigger that can show a dialog reserves only when the reserving page answers dialogs, so it never fails after
// the trigger ran; a wait needs no page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reachable_dialog_reserves_only_with_a_page_that_answers_it() {
    let wait = json!({"type":"v2Wait","value":"0","valueType":"value","indent":0});
    for (effect, host, expected) in [(ask_name(), None, None), (ask_name(), Some(page_host(false)), None),
        (ask_name(), Some(page_host(true)), Some(true)), (wait, None, Some(false))] {
        let harness = setup_character("http://127.0.0.1:9", json!({}), None, start_trigger(json!([effect])));
        let reservation = match host { Some(host) => harness.reservation_with_host(host).await, None => harness.reservation().await };
        match (reservation, expected) {
            (Reservation::Ticket { page_calls, .. }, Some(expected)) => assert_eq!(page_calls, expected),
            (Reservation::Unsupported { unsupported }, None) => assert_eq!(unsupported, "triggers"),
            (reservation, expected) => panic!("expected {expected:?}: {reservation:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_foreign_history_activates_lore_and_uses_only_the_current_note() {
    // As in the Send oracle, a plugin wrote the legacy field after activation migrated it to the note.
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let seed = fixture();
    let mut root = seed["root"].clone();
    root["ollamaURL"] = json!(server.origin);
    root["modules"] = json!([
        {"id":"gallery","namespace":"photos","assets":[["modulePhoto","assets/pic.png","png"]]},
        {"id":"backup","namespace":"photos","assets":[]},
        {"id":"off","namespace":"hidden","assets":[]}
    ]);
    root["enabledModules"] = json!(["backup"]);
    let mut preset = seed["preset"].clone();
    preset["promptTemplate"] = json!([{"type":"lorebook"},{"type":"authornote"},{"type":"chat","rangeStart":0,"rangeEnd":"end"}]);
    preset["promptSettings"] = json!({"sendName":true,"trimStartNewChat":true});
    preset["messageNameTemplate"] = json!("[{{char}}] {{slot}}");
    preset["namedMessageRole"] = json!("user");
    let mut conversation = seed["conversation"].clone();
    let note = "Current\nMigrated instruction";
    conversation["note"] = json!(note);
    conversation["modules"] = json!(["gallery"]);
    conversation["message"] = json!([
        {"role":"user","data":"","disabled":"allBefore","chatId":"reset"},
        {"role":"char","data":"needle","saying":"foreign","chatId":"known"},
        {"role":"char","data":"Earlier.","saying":"missing","chatId":"missing"},
        {"role":"user","chatId":"question",
            "data":"Question. {{moduleenabled::photos}} {{moduleassetlist::photos}}{{asset_prompt::modulePhoto}}"}
    ]);
    let mut character = seed["character"].clone();
    character["name"] = json!("I");
    character["firstMessage"] = json!("");
    character["postHistoryInstructions"] = json!("Restored by plugin");
    character["loreSettings"] = json!({"tokenBudget":1000,"scanDepth":3,"recursiveScanning":false});
    character["globalLore"] = json!([{"key":"needle","secondkey":"","insertorder":100,"comment":"",
        "content":"Matched lore. {{module_enabled::hidden}} [{{module_assetlist::hidden}}]",
        "mode":"normal","alwaysActive":false,"selective":false},
        {"key":"Other","secondkey":"","insertorder":100,"comment":"","content":"Speaker name only.",
        "mode":"normal","alwaysActive":false,"selective":false}]);
    character["chats"] = json!([conversation]);
    let mut other = seed["character"].clone();
    other["chaId"] = json!("foreign");
    other["name"] = json!("Other");
    other["chats"] = json!([{"id":"other-chat","name":"Other chat","message":[]}]);
    let harness = setup_characters(root, preset, &[character, other]);
    store_send_image(&harness, "image/png");
    let mut expected_history = harness.messages();
    assert_eq!(&expected_history, conversation["message"].as_array().unwrap());
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    // Ollama sends text only, even when the prompt resolves a module image.
    let body = serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap();
    assert_eq!(body["messages"], json!([
        {"role":"system","content":"Matched lore. 0 []"},{"role":"system","content":note},
        {"role":"user","content":"[I] needle"},{"role":"user","content":"[I] Earlier."},
        {"role":"user","content":r#"[I] Question. 1 ["modulePhoto"]"#}
    ]), "send module CBS");
    let stored = with_store(harness.state(), |store| store.read_character("character", None)).unwrap().unwrap().value;
    assert_eq!(stored["postHistoryInstructions"], "Restored by plugin");
    assert_eq!(harness.conversation()["note"], note);
    let after = harness.messages();
    // The chat parser saves module CBS results. Only the provider prompt consumes the image marker.
    expected_history[3]["data"] = json!(r#"Question. 1 ["modulePhoto"]{{asset_prompt::modulePhoto}}"#);
    assert_eq!(after.len(), expected_history.len() + 1);
    assert_eq!(&after[..expected_history.len()], &expected_history);
    assert_eq!(after[expected_history.len()]["data"], "Synthetic response.");
}

fn manage_send_media(harness: &Harness) {
    let root = with_store(harness.state(), |store| Ok(store.repository_root().to_path_buf())).unwrap();
    harness.app.manage(crate::app_paths::AppPaths::isolated(root).unwrap());
    harness.app.manage(crate::native_media::ipc::NativeMediaIpcState::default());
}

fn gemini_image_route(origin: &str, retries: u32, bans: &[&str]) -> Harness {
    let mut seed = fixture();
    let root = &mut seed["root"];
    root["requestRetrys"] = json!(retries);
    root["banCharacterset"] = json!(bans);
    root["antiServerOverloads"] = json!(true);
    root["additionalParams"] = json!([
        ["header::Authorization", "Bearer  image-auth-token"], ["header::X-Goog-Api-Key", "image-header-key"],
        ["header::apiKey", "image-alias-key"], ["header::X-Trace", "ordinary-trace"]
    ]);
    root["useStreaming"] = json!(true);
    root["risunestInlayFormat"] = json!("original");
    root["google"] = json!({"accessToken":"unused-image-key"});
    let preset = &mut seed["preset"];
    preset["aiModel"] = json!("reverse_proxy");
    preset["customAPIFormat"] = json!(5);
    preset["customProxyRequestModel"] = json!("gemini-synthetic");
    preset["forceReplaceUrl"] = json!(format!("{origin}/gemini"));
    preset["proxyKey"] = json!("image-proxy-key");
    preset["outputImageModal"] = json!(true);
    seed["conversation"]["message"] = seed["messages"].take();
    seed["character"]["chats"] = json!([seed["conversation"]]);
    let harness = setup_database(seed["root"].take(), seed["preset"].take(), seed["character"].take());
    manage_send_media(&harness);
    harness
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_ticket_rejects_new_image_output_before_dispatch() {
    let server = serve("200 OK", "{}", false).await;
    let harness = gemini_image_route(&server.origin, 0, &[]);
    let set_images = |enabled: bool| with_store_mut(harness.state(), |store| {
        let mut preset = store.read_preset("preset-a", None)?.unwrap().value;
        preset["outputImageModal"] = json!(enabled);
        store.commit(&crate::persistent_store::WorkingSetCommit {
            expected_revision: store.revision()?, replace_presets: Some(vec![preset]), ..Default::default()
        })
    }).unwrap();
    set_images(false);
    let ticket = harness.reserve().await;
    assert_eq!(harness.status(&ticket).await.phase, Phase::Reserved);
    set_images(true);
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.dispatch), (Phase::Stale, RouteDispatch::None), "image mode changed after reservation");
    assert_eq!(server.requests(), 0);
}

// Resolve through Gallery and the CAS, including while the plugin callback is waiting.
fn gallery_marker(harness: &Harness, png: &[u8]) -> String {
    with_store_mut(harness.state(), |store| {
        let page = store.gallery_page(&serde_json::from_value(json!({"type":"image"})).unwrap())?;
        assert_eq!(page.total, 1, "image published exactly once");
        let alias = &page.items[0].alias;
        assert_eq!(uuid::Uuid::parse_str(&alias.key).unwrap().get_version_num(), 4);
        assert_eq!(alias.name, alias.key);
        assert_eq!(alias.mime, "image/png");
        assert_eq!((alias.width, alias.height), (Some(3), Some(2)));
        assert_eq!(alias.metadata["charId"], "character", "image character target");
        assert_eq!(alias.metadata["chatId"], "conversation", "image conversation target");
        assert!(alias.metadata["createdAt"].as_u64().unwrap() > 0);
        let cas = crate::asset_repository::PayloadCas::new(store.repository_root()).unwrap();
        assert_eq!(cas.read_object(alias.object_hash.as_ref().unwrap()).unwrap().unwrap(), png);
        Ok(format!("{{{{inlayeddata::{}}}}}", alias.key))
    }).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gemini_image_replies_publish_before_usage_and_survive_stop() {
    use super::host_port::HostExchange;
    use base64::{engine::general_purpose::STANDARD, Engine};
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(3, 2).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    let png = bytes.into_inner();
    let encoded = STANDARD.encode(&png);
    let image = json!({"inlineData":{"mimeType":"image/png","data":encoded}});
    let echo = "image-proxy-key image-auth-token image-header-key image-alias-key ordinary-trace";
    let shown = "[redacted] [redacted] [redacted] [redacted] ordinary-trace";
    for case in ["image", "mixed", "edit-only", "stop", "invalid"] {
        let parts = match case {
            "mixed" => json!([{"text":format!("Before {echo}")}, image, {"text":"After"}]),
            "invalid" => json!([image, {"inlineData":{"mimeType":"image/png","data":"invalid%%%base64"}}]),
            _ => json!([image]),
        };
        let reply = json!({"candidates":[{"content":{"parts":parts}}],"usageMetadata":{"totalTokenCount":12,"details":[{"message":echo}]}});
        // Stop at the first item's usage callback, before the second image can be published.
        let response = if case == "stop" { json!([reply, {"candidates":[{"content":{"parts":[image]}}]}]) } else { reply };
        let server = serve("200 OK", &response.to_string(), false).await;
        let harness = gemini_image_route(&server.origin, 1, &[]);
        let before = harness.messages();
        let observed = matches!(case, "mixed" | "stop" | "edit-only");
        let ticket = if observed {
            let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
                "plugins":{"settled":true,"editProcess":0,"editOutput":1,"replacerBeforeRequest":0,
                    "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":u32::from(case != "edit-only")}});
            let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("image hooks refused") };
            ticket
        } else if case == "image" {
            // A background page has an exchange port but no plugin callback to serve.
            let Reservation::Ticket { ticket, page_calls: true, .. } = harness.reservation_with_host(page_host(true)).await
                else { panic!("image-only send with page calls refused") };
            ticket
        } else { harness.reserve().await };
        let execute = spawn_execute(&harness, &ticket);
        let mut published = None;
        if observed {
            let mut consumer = uuid::Uuid::new_v4().to_string();
            let exchange = |page: &str, holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), page.to_owned(), true, holding, answer, wait);
            // Without a usage interceptor the output worker makes the first call after publication.
            let steps: &[&str] = if case == "edit-only" { &["publish", "output"] } else { &["request", "publish", "usage", "output"] };
            for &step in steps {
                let next = exchange(&consumer, None, None, Some(25_000)).await
                    .unwrap_or_else(|error| panic!("{case} callback unavailable: {step}: {error:?}"));
                let HostExchange::Call { id, .. } = next else { panic!("{case} callback unavailable: {step}: {next:?}") };
                let wire = serde_json::to_value(&next).unwrap();
                let call = &wire["call"];
                assert!(!call.to_string().contains(&encoded));
                match step {
                    "request" => assert_eq!(call["label"], "gemini_base", "image request buffered before hooks"),
                    "publish" => {
                        assert_eq!(call, &json!({"kind":"inlayPublished"}), "image callback must acknowledge publication");
                        published = Some(gallery_marker(&harness, &png));
                        assert_eq!(harness.messages(), before);
                        if case == "stop" {
                            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
                            break;
                        }
                        if case == "mixed" {
                            // A replacement page can still adopt this commit before serving the callback.
                            consumer = uuid::Uuid::new_v4().to_string();
                            let repeated = exchange(&consumer, None, None, None).await.unwrap();
                            assert_eq!(serde_json::to_value(repeated).unwrap(), wire, "replacement page adopts the same inlay");
                        }
                    }
                    "usage" => {
                        assert_eq!(call["label"], "meta_gemini", "image usage after publication");
                        assert_eq!(call["body"]["usageMetadata"], json!({"totalTokenCount":12,"details":[{"message":shown}]}),
                            "image usage credentials");
                    }
                    _ => {
                        assert_eq!(call["mode"], "editoutput", "no repeat inlay acknowledgment before output");
                        let marker = published.as_ref().unwrap();
                        if case == "edit-only" { assert_eq!(call["text"], marker.as_str(), "edit-only image marker"); }
                        else { assert_eq!(call["text"], format!("Before {shown}\n\n{marker}\n\nAfter"), "image output credentials"); }
                    }
                }
                let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
                exchange(&consumer, Some(id), Some(answer), None).await
                    .unwrap_or_else(|error| panic!("{case} callback unavailable: {step} reply: {error:?}"));
            }
        }
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        let expected = match case { "stop" => Phase::Cancelled, "invalid" => Phase::Failed, _ => Phase::Completed };
        assert_eq!(status.phase, expected, "{case}: image settlement: {status:?}");
        assert_eq!(harness.execute(&ticket).await.phase, expected);
        assert_eq!(server.requests(), 1, "{case}: image response replayed");
        let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(body["generation_config"]["responseModalities"], json!(["TEXT","IMAGE"]), "live image modalities");
        let marker = gallery_marker(&harness, &png);
        if let Some(id) = published { assert_eq!(marker, id, "published image replaced"); }
        match case {
            "image" | "edit-only" => assert_eq!(harness.messages().last().unwrap()["data"], marker, "image-only reply"),
            "mixed" => assert_eq!(harness.messages().last().unwrap()["data"], format!("Before {shown}\n\n{marker}\n\nAfter"), "mixed image reply"),
            _ => assert_eq!(harness.messages(), before, "{case}: incomplete image reply stored"),
        }
        let journal = with_store(harness.state(), |store| Ok(generation_journal(store))).unwrap();
        let exposed = json!([journal,status,harness.messages()]).to_string();
        for private in [&encoded[..], "invalid%%%base64", "image-proxy-key", "unused-image-key", "data:image/",
            "image-auth-token", "image-header-key", "image-alias-key"] {
            assert!(!exposed.contains(private), "{case}: private image data in send result");
        }
    }

    use super::ollama_transport_tests::generation::loopback::{respond, serve as serve_wire, End};
    // Latn matches the generated inlay marker itself. A text-only response on the same route can still retry.
    for (published, first) in [(true, image), (false, json!({"text":"blocked"}))] {
        let reply = |part: Value| {
            let body = json!({"candidates":[{"content":{"parts":[part]}}]});
            respond("200 OK", &[], vec![serde_json::to_vec(&body).unwrap()], End::Finish)
        };
        let server = serve_wire(|_, _| vec![reply(first), reply(json!({"text":"안녕"}))]).await;
        let harness = gemini_image_route(&server.origin, 1, &["Latn"]);
        let before = harness.messages();
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        if published {
            assert_eq!(server.requests().len(), 1, "charset rejection replayed a published image");
            assert_eq!((status.phase, status.output), (Phase::Failed, RouteOutput::None));
            let failure = status.failure.unwrap();
            assert_eq!((failure.category.as_str(), failure.field.as_deref()), ("inlay", Some("banned-after-image")));
            assert_eq!(failure.sdk_message.as_deref(), Some("The reply contains banned characters. The generated image was saved to the Gallery."));
            assert_eq!(harness.messages(), before, "banned marker reached the conversation");
            gallery_marker(&harness, &png);
        } else {
            assert_eq!(status.phase, Phase::Completed, "text-only charset retry: {status:?}");
            assert_eq!(server.requests().len(), 2);
            assert_eq!(harness.messages().last().unwrap()["data"], "안녕");
        }
    }

    // The overload repeats the prepared request before the outer retry policy sees the rejection.
    let server = serve_wire(|_, _| vec![
        respond("429 Too Many Requests", &[], vec![b"RESOURCE_EXHAUSTED".to_vec()], End::Finish),
        respond("403 Forbidden", &[], vec![format!("Rejected {echo}").into_bytes()], End::Finish),
    ]).await;
    let harness = gemini_image_route(&server.origin, 0, &[]);
    let before = harness.messages();
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.output), (Phase::Failed, RouteOutput::None));
    assert_eq!(harness.messages(), before);
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.http_status), ("http", Some(403)));
    assert_eq!(failure.sdk_message.as_deref(), Some("\"Rejected [redacted] [redacted] [redacted] [redacted] [redacted]\" (status: 403)"),
        "image retry diagnostic credentials");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.path, "/gemini/models/gemini-synthetic:generateContent?key=image-proxy-key");
        assert_eq!(request.header("authorization"), Some("Bearer  image-auth-token"));
        assert_eq!(request.header("x-goog-api-key"), Some("image-header-key"));
        assert_eq!(request.header("apikey"), Some("image-alias-key"));
        assert_eq!(request.header("x-trace"), Some("ordinary-trace"));
    }
}

fn store_send_image(harness: &Harness, mime: &str) {
    manage_send_media(harness);
    with_store_mut(harness.state(), |store| {
        crate::external_storage::lww_tests::small_asset(store, "assets/pic.png", b"pic");
        let hash = crate::external_storage::lww_tests::small_asset(store, "assets/photo.png", &[1, 2, 3]);
        store.commit_asset_alias(&crate::persistent_store::AssetAlias {
            key: "photo".into(), object_hash: Some(hash), kind: "inlay".into(), size: 3,
            mime: mime.into(), name: "photo".into(), ext: "png".into(),
            inlay_type: Some("image".into()), width: Some(3), height: Some(2), metadata: json!({}),
        }, store.revision()?)?;
        Ok(())
    }).unwrap();
}

fn inlay_route(origin: &str, message: &str, mime: &str) -> Harness {
    let seed = fixture();
    let mut root = seed["root"].clone();
    root["modules"] = json!([
        {"id":"off","assets":[["modulePhoto","assets/unselected.png","png"]]},
        {"id":"photos","namespace":"pictures","assets":[["local","assets/shadowed.png","png"],["modulePhoto","assets/pic.png","png"],["broken","assets/missing.png","png"]]}
    ]);
    root["enabledModules"] = json!(["photos"]);
    root["openAIKey"] = json!("synthetic-inlay-key");
    let mut preset = seed["preset"].clone();
    preset["aiModel"] = json!("gpt4o");
    let mut conversation = seed["conversation"].clone();
    conversation["message"] = json!([{"chatId":"ask","role":"user","data":message}]);
    let mut character = seed["character"].clone();
    character["chats"] = json!([conversation]);
    character["additionalAssets"] = json!([["local","assets/photo.png","png"],["legacy","legacy.png","png"]]);
    let harness = setup_database(root, preset, character);
    assert!(harness.app.manage(commands::OpenAiTestUrl(format!("{origin}/v1/chat/completions"))));
    store_send_image(&harness, mime);
    harness
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_inlay_image_reaches_both_previews_and_the_provider_body() {
    let server = serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":"Seen."}}]}"#, false).await;
    let harness = inlay_route(&server.origin, concat!(
        "Look {{module_enabled::pictures}} {{module_assetlist::pictures}} ",
        "{{inlay::photo}} {{asset_prompt::local}} {{asset_prompt::modulePhoto}} {{inlay::missing}}"
    ), "image/PNG");
    let revision = harness.revision();
    for kind in ["prompt", "body"] {
        let mut request = harness.reserve_request();
        request["kind"] = json!(kind);
        request["host"] = page_host(true);
        request["operation"] = json!(uuid::Uuid::new_v4().to_string());
        let preview = commands::preview(harness.handle(), serde_json::from_value(request).unwrap()).await.unwrap();
        let value = serde_json::to_value(preview).unwrap();
        let rendered = value[kind].to_string();
        assert_eq!(rendered.matches("data:image/png;base64,AQID").count(), 2, "{kind}: {value}");
        assert_eq!(rendered.matches("data:image/png;base64,cGlj").count(), 1, "{kind}: {value}");
        assert!(!rendered.contains("{{inlay") && !rendered.contains("{{asset_prompt"));
        assert_eq!(harness.revision(), revision);
    }
    assert_eq!(server.requests(), 0);
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}") };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    assert_eq!(server.requests(), 1);
    let body = serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap();
    let mut parts = body["messages"].as_array().unwrap().iter().flat_map(|message| message["content"].as_array().into_iter().flatten());
    let urls = parts.clone().filter_map(|part| part["image_url"]["url"].as_str()).collect::<Vec<_>>();
    assert!(parts.any(|part| part["text"].as_str().is_some_and(|text|
        text.contains(r#"Look 1 ["local","modulePhoto","broken"]"#))), "image module CBS: {body}");
    assert_eq!(urls, ["data:image/png;base64,AQID", "data:image/png;base64,AQID", "data:image/png;base64,cGlj"], "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_inlay_missing_module_file_fails_before_dispatch() {
    let server = serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":"Unexpected."}}]}"#, false).await;
    let harness = inlay_route(&server.origin, "Look {{asset_prompt::broken}}", "image/png");
    let before = harness.messages();
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.failure.and_then(|failure| failure.sdk_message).as_deref(), Some("Missing asset: assets/missing.png"));
    assert_eq!(server.requests(), 0);
    assert_eq!(harness.messages(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_send_resolves_page_media_on_the_provider_body() {
    use super::host_port::HostExchange;
    let server = serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":"Seen."}}]}"#, false).await;
    let harness = inlay_route(&server.origin, "Look {{asset_prompt::legacy}}", "image/png");
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}") };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
    let task = spawn_execute(&harness, &ticket);
    let offer = bounded(exchange(None, None)).await.unwrap();
    let HostExchange::Call { id, .. } = offer else {
        assert_eq!(server.requests(), 0);
        panic!("ordinary Send lost page media: {offer:?}");
    };
    assert_eq!(json!(offer)["call"], json!({"kind":"assetImage","path":"legacy.png"}));
    let url = "data:image/png;base64,BwgJ";
    let part = json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":url}).to_string()});
    let next = bounded(exchange(Some(id), Some(serde_json::from_value(part).unwrap()))).await.unwrap();
    assert!(matches!(next, HostExchange::Closed));
    bounded(task).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    assert_eq!(server.requests(), 1);
    let body = serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap();
    let urls = body["messages"].as_array().unwrap().iter().flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["image_url"]["url"].as_str()).collect::<Vec<_>>();
    assert_eq!(urls, [url]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_inlay_preview_serves_canvas_and_legacy_asset_without_a_ticket() {
    use super::host_port::HostExchange;
    use crate::native_script::input_host;
    let harness = inlay_route("http://127.0.0.1:9", "Look {{inlay::photo}} {{asset_prompt::legacy}}", "image/gif");
    let revision = harness.revision();
    for stored in [false, true] {
        let operation = uuid::Uuid::new_v4().to_string();
        let consumer = uuid::Uuid::new_v4().to_string();
        let mut request = harness.reserve_request();
        request["kind"] = json!("prompt");
        request["host"] = page_host(true);
        request["operation"] = json!(operation);
        let task = tokio::spawn(commands::preview(harness.handle(), serde_json::from_value(request).unwrap()));
        let exchange = |holding, answer| input_host::exchange(commands::previews(), &operation, &consumer, true,
            holding, answer, Some(25_000), None);
        let mut next = exchange(None, None).await.unwrap();
        for (expected, value) in [
            (json!({"kind":"inlayImage","key":"photo"}), if stored { json!("stored") } else {
                json!({"data":"data:image/webp;base64,BAUG","width":4,"height":7}) }),
            (json!({"kind":"assetImage","path":"legacy.png"}), json!("data:image/png;base64,BwgJ")),
        ] {
            let HostExchange::Call { id, .. } = next else { panic!("expected {expected}, got {next:?}"); };
            assert_eq!(serde_json::to_value(&next).unwrap()["call"], expected);
            let part = json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":value}).to_string()});
            next = exchange(Some(id), Some(serde_json::from_value(part).unwrap())).await.unwrap();
        }
        assert!(matches!(next, HostExchange::Closed));
        let result = serde_json::to_value(bounded(task).await.unwrap().unwrap()).unwrap();
        let text = result["prompt"].to_string();
        assert!(text.contains(if stored { "data:image/gif;base64,AQID" } else { "data:image/webp;base64,BAUG" }), "{result}");
        assert!(text.contains("data:image/png;base64,BwgJ"));
        assert_eq!(harness.revision(), revision);
        assert!(harness.active().await.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_inlay_generated_during_start_is_captioned_once_and_cancellable() {
    use super::host_port::HostExchange;
    for mode in ["success", "failure", "cancel", "stop"] {
        let server = serve("200 OK", &reply(json!("A lake.")), false).await;
        let mut character = start_trigger(json!([
            {"type":"v2ImgGen","value":"sky","valueType":"value","negValue":"clouds","negValueType":"value","outputVar":"pic","indent":0},
            {"type":"v2ModifyChat","index":"0","indexType":"value","value":"pic","valueType":"var","indent":0}
        ]));
        character["lowLevelAccess"] = json!(true);
        let harness = setup_character(&server.origin, json!({}), Some(json!([{"role":"user","chatId":"ask","data":"Before."}])), character);
        let reservation = harness.reservation_with_host(page_host(true)).await;
        let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
        let task = spawn_execute(&harness, &ticket);
        let mut next = exchange(None, None).await.unwrap();
        for kind in ["image", "inlayCaption"] {
            let HostExchange::Call { id, .. } = next else { panic!("expected {kind}, got {next:?}"); };
            let call = &serde_json::to_value(&next).unwrap()["call"];
            assert_eq!(call["kind"], kind);
            let answer = if kind == "image" {
                // The generation command publishes its alias after the owner has taken its preparation snapshot.
                store_send_image(&harness, "image/png");
                json!({"ok":true,"value":"{{inlay::photo}}"})
            } else {
                assert_eq!(call["key"], "photo");
                // The page re-enters the native provider image command before captioning.
                let app = harness.handle();
                let converted = bounded(tokio::task::spawn_blocking(move || {
                    crate::native_media::provider_image_for_test(&app, "photo")
                })).await.unwrap().unwrap();
                assert!(matches!(converted, crate::native_media::provider_image::ProviderImage::Stored { .. }));
                if matches!(mode, "cancel" | "stop") {
                    let reason = if mode == "stop" { CancelReason::User } else { CancelReason::Edit };
                    commands::cancel(harness.handle(), ticket.clone(), reason).await.unwrap();
                    break;
                }
                if mode == "failure" { json!({"ok":false,"message":"caption failed"}) } else { json!({"ok":true,"value":"blue sky"}) }
            };
            let part = json!({"id":id,"index":0,"last":true,"text":answer.to_string()});
            next = exchange(Some(id), Some(serde_json::from_value(part).unwrap())).await.unwrap();
        }
        bounded(task).await.unwrap();
        let status = harness.settled(&ticket).await;
        match mode {
            "success" => {
                assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
                assert_eq!(server.requests(), 1);
                assert!(String::from_utf8_lossy(&server.bodies()[0]).contains("[blue sky]"));
                assert_eq!(harness.messages()[0]["data"], "{{inlay::photo}}");
            }
            "failure" => {
                assert_eq!(status.phase, Phase::Failed);
                assert_eq!(status.failure.and_then(|failure| failure.sdk_message).as_deref(), Some("caption failed"));
                assert_eq!(server.requests(), 0);
            }
            _ => assert_eq!((status.phase, server.requests()), (Phase::Cancelled, 0)),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn script_image_calls_cross_the_page_port_and_store_the_oracle_answers() {
    use super::host_port::HostExchange;
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/trigger.cases.json")).unwrap();
    let oracle: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/trigger.expected.json")).unwrap();
    let case = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == "lua-script-image").unwrap();
    let expected = &oracle["cases"].as_array().unwrap().iter().find(|row| row["id"] == case["id"]).unwrap()["result"];
    assert_eq!(expected["start"]["errors"], 0);
    let answers = case["images"].as_array().unwrap();
    let calls = expected["images"].as_array().unwrap();
    assert_eq!((calls.len(), answers.len()), (2, 2));
    for source in ["declarative", "lua", "output", "cancel"] {
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let mut character = match source {
            "declarative" => start_trigger(json!([{"type":"v2ImgGen","value":"sky","valueType":"value","negValue":"clouds",
                "negValueType":"value","outputVar":"good","indent":0}])),
            "output" => start_trigger(json!([{"type":"triggerlua","code":
                "onOutput = async(function(id) setChatVar(id, 'good', generateImage(id, 'sky', 'clouds', {orientation='portrait'}):await()) end)"}])),
            _ => json!({"triggerscript": case["triggers"]}),
        };
        character["lowLevelAccess"] = json!(true);
        character["image"] = json!("assets/captured.png");
        let harness = setup_character(&server.origin, json!({}), None, character);
        assert!(matches!(harness.reservation_with_host(page_host(false)).await, Reservation::Unsupported { .. }), "{source}");
        let reservation = harness.reservation_with_host(page_host(true)).await;
        let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{source}: {reservation:?}"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
        let execute = spawn_execute(&harness, &ticket);
        let mut next = exchange(None, None, Some(25_000)).await.unwrap();
        for (index, (call, answer)) in calls.iter().zip(answers).take(if source == "lua" { 2 } else { 1 }).enumerate() {
            let HostExchange::Call { id, .. } = next else { panic!("{source} {index}: expected image, got {next:?}"); };
            let mut want = json!({"kind":"image", "prompt":call[1], "negative":call[2], "v2":source == "declarative",
                "character":{"chaId":"character","image":"assets/captured.png"}});
            if source != "declarative" && !call[3].is_null() { want["orientation"] = call[3].clone(); }
            assert_eq!(serde_json::to_value(&next).unwrap()["call"], want, "{source} {index}");
            if source == "cancel" {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::Edit).await.unwrap();
                break;
            }
            let text = answer.as_str().map(|key| format!("{{{{inlay::{key}}}}}")).unwrap_or_else(|| "Error: Image generation failed".to_owned());
            let part = json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":text}).to_string()});
            next = exchange(Some(id), Some(serde_json::from_value(part).unwrap()), Some(25_000)).await.unwrap();
        }
        let _ = bounded(execute).await.unwrap();
        let status = harness.settled(&ticket).await;
        if source == "cancel" {
            assert_eq!((status.phase, status.cancel_decision, server.requests()), (Phase::Cancelled, Some(CancelReason::Edit), 0));
        } else {
            assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{source}");
            let stored = &harness.conversation()["scriptstate"];
            assert_eq!(stored["$good"], "{{inlay::lua-image}}", "{source}");
            if source == "lua" {
                for entry in expected["start"]["scriptstate"].as_array().unwrap() {
                    assert_eq!(stored[entry[0].as_str().unwrap()], entry[1][1], "{entry}");
                }
            }
        }
    }
}

// Opening an async dialog releases the page to receive more calls before the user answers.
async fn lua_dialog_part(harness: &Harness, ticket: &Ticket, consumer: &str, id: risunest_sync_wire::stamp::DecimalU64,
    answer: Option<Value>) {
    let part = match answer {
        Some(answer) => json!({"id":id,"index":0,"last":true,"text":answer.to_string()}),
        None => json!({"id":id,"index":0,"last":true,"opened":true,"text":""}),
    };
    let reply = commands::host_exchange(harness.handle(), ticket.clone(), consumer.to_owned(), false, Some(id),
        Some(serde_json::from_value(part).unwrap()), None).await.unwrap();
    assert!(matches!(reply, super::host_port::HostExchange::Idle | super::host_port::HostExchange::Closed), "{reply:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_dialogs_replay_the_typescript_calls_and_stored_answers() {
    use super::host_port::HostExchange;
    use sha2::{Digest, Sha256};
    let source = include_bytes!("../../../tests/fixtures/rust-core/lua/interactions.cases.json");
    let corpus: Value = serde_json::from_slice(source).unwrap();
    let oracle: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/interactions.expected.json")).unwrap();
    assert_eq!(oracle["fixtureSha256"], json!(hex::encode(Sha256::digest(source))));
    let cases = corpus["cases"].as_array().unwrap();
    let recorded = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.len(), recorded.len());
    for required in ["dialogs", "dropped", "denied"] {
        assert!(cases.iter().any(|case| case["id"] == required));
    }
    for (case, row) in cases.iter().zip(recorded) {
        assert_eq!(row["id"], case["id"]);
        if case["id"] == "similarity" { continue; } // Replayed with MiniLM in trigger_similarity.
        let label = &case["id"];
        let result = &row["result"];
        assert_eq!(result["errors"], 0, "{label}");
        let mut character = start_trigger(json!([{"type":"triggerlua","code":case["code"]}]));
        character["lowLevelAccess"] = case["lowLevelAccess"].clone();
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, character);
        if label == "dialogs" {
            assert!(matches!(harness.reservation_with_host(page_host(false)).await, Reservation::Unsupported { .. }));
        }
        let reservation = harness.reservation_with_host(page_host(true)).await;
        let Reservation::Ticket { ticket, page_calls: true, local_embedding: false, .. } = reservation
            else { panic!("{label}: {reservation:?}"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let receive = || commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let mut next = receive().await.unwrap();
        let mut answers = case["answers"].as_array().unwrap().iter();
        for call in result["hosts"].as_array().unwrap() {
            let HostExchange::Call { id, .. } = next else { panic!("{label}: expected {call}, got {next:?}"); };
            let kind = call[0].as_str().unwrap().strip_prefix("alert").unwrap().to_ascii_lowercase();
            let mut expected = json!({"kind":"dialog","type":kind,"msg":call[1]});
            let deferred = !matches!(kind.as_str(), "normal" | "error");
            if deferred { expected["deferred"] = json!(true); }
            assert_eq!(serde_json::to_value(&next).unwrap()["call"], expected, "{label}");
            let mut answer = json!({"ok":true});
            if deferred {
                lua_dialog_part(&harness, &ticket, &consumer, id, None).await;
                answer["value"] = answers.next().unwrap().clone();
            }
            // A discarded promise must not block either the following notice or the send.
            if !deferred || label != "dropped" { lua_dialog_part(&harness, &ticket, &consumer, id, Some(answer)).await; }
            next = receive().await.unwrap();
        }
        assert!(answers.next().is_none(), "{label}");
        assert!(matches!(next, HostExchange::Closed), "{label}: {next:?}");
        let _ = bounded(execute).await.unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{label}");
        assert!(result["result"].is_string(), "{label}");
        assert_eq!(harness.conversation()["scriptstate"]["$result"], result["result"], "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_dialogs_resume_the_request_listener_output_listener_and_output_trigger() {
    for stop in [true, false] { assert_output_dialog(stop).await; }
}

async fn assert_output_dialog(stop: bool) {
    use super::host_port::HostExchange;
    let code = r#"
        listenEdit("editRequest", function(id, messages)
            messages[#messages].content = alertInput(id, "request"):await()
            return messages
        end)
        listenEdit("editOutput", function(id, text)
            return text .. alertInput(id, "reply"):await()
        end)
        onOutput = async(function(id)
            local confirmed = alertConfirm(id, "keep?"):await()
            if confirmed then alertNormal(id, "answered") end
            setChatVar(id, "confirmed", tostring(confirmed))
        end)
    "#;
    let root = json!({"enabledModules":["dialogs"],"modules":[{"id":"dialogs","name":"Synthetic dialogs",
        "trigger":[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}]});
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, root, None);
    assert!(matches!(harness.reservation_with_host(page_host(false)).await, Reservation::Unsupported { .. }));
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let receive = || commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000));
    let execute = spawn_execute(&harness, &ticket);
    let mut next = receive().await.unwrap();
    for (kind, message, value, sent) in [("input", "request", json!("Edited request."), 0),
        ("input", "reply", json!(" Edited."), 1), ("confirm", "keep?", json!(stop), 1)] {
        let HostExchange::Call { id, .. } = next else { panic!("expected {message}, got {next:?}"); };
        assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"dialog","type":kind,"msg":message,"deferred":true}));
        assert_eq!(server.requests(), sent, "{message}");
        lua_dialog_part(&harness, &ticket, &consumer, id, None).await;
        if stop && kind == "confirm" {
            let status = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!(status.cancel_decision, Some(CancelReason::User));
        }
        lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true,"value":value}))).await;
        next = receive().await.unwrap();
    }
    if stop {
        // The notice after the answer proves that a user Stop did not interrupt the handler.
        let HostExchange::Call { id, .. } = next else { panic!("Stop lost the pending answer: {next:?}"); };
        assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"dialog","type":"normal","msg":"answered"}));
        lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true}))).await;
        let _ = bounded(execute).await.unwrap();
        assert_eq!((harness.settled(&ticket).await.phase, server.requests()), (Phase::Cancelled, 1));
        return;
    }
    assert!(matches!(next, HostExchange::Closed), "{next:?}");
    let _ = bounded(execute).await.unwrap();
    assert_eq!((harness.settled(&ticket).await.phase, server.requests()), (Phase::Completed, 1));
    let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "Edited request.");
    assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response. Edited.");
    assert_eq!(harness.conversation()["scriptstate"]["$confirmed"], "false");
}

// A start trigger's dialog crosses the host port while the send prepares, after its wait, and the answer is stored as TS
// stores it. A user Stop leaves the dialog waiting and the send ends Cancelled after the answer; a hard stop, or a new
// document that loses the dialog, ends the send at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trigger_dialogs_cross_the_host_port_while_the_send_prepares() {
    for outcome in ["answered", "stop", "edit", "lost"] {
        assert_dialog_outcome(outcome, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_dialogs_wait_after_stop_and_cancel_on_edit_or_document_loss() {
    for outcome in ["stop", "edit", "lost", "reset-before-open", "reset"] {
        assert_dialog_outcome(outcome, true).await;
    }
}

async fn assert_dialog_outcome(outcome: &str, lua: bool) {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let pause = json!({"type":"v2Wait","value":"0","valueType":"value","indent":0});
    let effects = if lua {
        json!([{"type":"triggerlua","code":r#"onStart = async(function(id)
            setChatVar(id, "name", "pending")
            local name = alertInput(id, "name?"):await()
            setChatVar(id, "name", name)
        end)"#}])
    } else { json!([pause, ask_name()]) };
    let harness = setup_character(&server.origin, json!({}), None, start_trigger(effects));
    let before = harness.messages();
    let Reservation::Ticket { ticket, page_calls: true, .. } = harness.reservation_with_host(page_host(true)).await
        else { panic!("{outcome}: the dialog should reserve with the page"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
    let execute = spawn_execute(&harness, &ticket);
    let call = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("{outcome}: expected the dialog: {call:?}"); };
    let mut expected = json!({ "kind": "dialog", "type": "input", "msg": "name?" });
    if lua { expected["deferred"] = json!(true); }
    assert_eq!(serde_json::to_value(&call).unwrap()["call"], expected, "{outcome}");
    if lua && outcome != "reset-before-open" {
        lua_dialog_part(&harness, &ticket, &consumer, id, None).await;
        assert!(harness.conversation()["scriptstate"].get("$name").is_none(), "Lua variables commit at stage end");
    }
    assert_eq!(server.requests(), 0, "{outcome}");
    let answer = || serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": r#"{"ok":true,"value":"Typed name"}"# })).unwrap();
    match outcome {
        "answered" => { exchange(Some(id), Some(answer()), None).await.unwrap(); }
        "stop" => {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            let held = exchange(Some(id), None, Some(500)).await.unwrap();
            assert!(matches!(held, HostExchange::Idle), "Stop leaves the dialog open: {held:?}");
            if lua { lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true,"value":"Typed name"}))).await; }
            else { exchange(Some(id), Some(answer()), None).await.unwrap(); }
        }
        "edit" => { commands::cancel(harness.handle(), ticket.clone(), CancelReason::Edit).await.unwrap(); }
        "lost" => {
            let replacement = uuid::Uuid::new_v4().to_string();
            commands::host_exchange(harness.handle(), ticket.clone(), replacement, false, None, None, None).await.unwrap();
        }
        "reset-before-open" | "reset" => harness.state().reset_renderer_session().unwrap(),
        _ => unreachable!(),
    }
    let _ = bounded(execute).await.unwrap();
    let status = harness.settled(&ticket).await;
    let name = harness.conversation()["scriptstate"]["$name"].clone();
    if outcome == "answered" {
        assert_eq!((status.phase, name, server.requests()), (Phase::Completed, json!("Typed name"), 1));
        assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
        return;
    }
    let reason = match outcome { "stop" => CancelReason::User, "edit" => CancelReason::Edit, _ => CancelReason::Authority };
    assert_eq!((status.phase, status.cancel_decision, status.dispatch, server.requests()),
        (Phase::Cancelled, Some(reason), RouteDispatch::None, 0), "{outcome}");
    assert_eq!(harness.messages(), before, "{outcome}");
    // A Stop keeps what the trigger wrote after the dialog, as TS does.
    assert_eq!(name, if outcome == "stop" { json!("Typed name") } else { Value::Null }, "{outcome}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_native_no_longer_knows_is_reported_by_its_own_error_code() {
    let harness = setup("http://127.0.0.1:9", json!({}), None);
    let ticket = harness.reserve().await;
    let unknown: Ticket = serde_json::from_value(json!({ "epoch": ticket.epoch, "sequence": "999" })).unwrap();
    let expired: Ticket = serde_json::from_value(json!({ "epoch": "synthetic-previous-epoch", "sequence": "1" })).unwrap();
    let consumer = uuid::Uuid::new_v4().to_string();
    for (ticket, code) in [(unknown, "unknown-ticket"), (expired, "expired-ticket")] {
        let error = commands::status(harness.handle(), ticket.clone(), None).await.unwrap_err();
        let expected = json!({ "code": "validation", "message": format!("native-generation:{code}") });
        assert_eq!(serde_json::to_value(&error).unwrap(), expected);
        let exchange = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, None, None, None).await.unwrap_err();
        assert_eq!(serde_json::to_value(&exchange).unwrap(), expected);
        assert!(commands::execute(harness.handle(), ticket).await.is_err(), "{code}");
    }
    let exchange = commands::host_exchange(harness.handle(), ticket, consumer, false, None, None, Some(60_000)).await.unwrap();
    assert_eq!(serde_json::to_value(exchange).unwrap(), json!({ "state": "closed" }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_init_refuses_an_oversized_user_agent() {
    assert!(commands::host_init(&"a".repeat(1025)).is_err());
    assert!(commands::host_init("bad\nvalue").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perr_failures_carry_the_text_the_typescript_route_shows() {
    let server = serve("500 Internal Server Error", r#"{"error":"Synthetic failure"}"#, false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed);
    let failure = status.failure.clone().unwrap();
    assert_eq!((failure.category.as_str(), failure.http_status, failure.sdk_message.as_deref()), ("http", Some(500), Some("Synthetic failure")));
    assert!(status.diagnostics_available);
    assert_eq!((status.output, server.requests()), (RouteOutput::None, 1));

    // A refused connection is the WebView fetch TypeError in the TS route.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://127.0.0.1:{}", closed.local_addr().unwrap().port());
    drop(closed);
    let harness = setup(&origin, json!({}), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    let failure = status.failure.unwrap();
    assert_eq!((status.phase, failure.category.as_str(), failure.sdk_message.as_deref()), (Phase::Failed, "network", Some("Failed to fetch")));

    for (body, message) in [
        (reply(json!(42)), "text.indexOf is not a function"),
        (reply(json!(["system:"])), "text.substring is not a function"),
        ("null".into(), "Cannot read properties of null (reading 'message')"),
    ] {
        let server = serve("200 OK", &body, false).await;
        let harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.output), (Phase::Failed, RouteOutput::None));
        assert_eq!(status.failure.unwrap().sdk_message.as_deref(), Some(message));
        assert_eq!(server.requests(), 1);
    }

    // The native parser reports a bounded cause and byte position, without copying the response body.
    let server = serve("200 OK", "{\"synthetic-private-field\":", false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.output), (Phase::Failed, RouteOutput::None));
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()),
        ("decode", Some("syntax"), Some("buffered-json")));
    let message = failure.sdk_message.unwrap();
    let position = message.strip_prefix("Invalid JSON at byte ").expect("native syntax diagnostic").parse::<usize>().unwrap();
    assert!(position > 0 && position <= "{\"synthetic-private-field\":".len());
    assert!(!message.contains("synthetic-private-field"));
    assert_eq!((server.requests(), harness.messages().len()), (1, 3));

    // Policy A: the fallback row is committed and the operation still fails.
    let server = serve("200 OK", &reply(json!([" alpha ", null, 7, ["nested", "tail"]])), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    let failure = status.failure.clone().unwrap();
    assert_eq!((status.phase.clone(), status.output), (Phase::Failed, RouteOutput::Committed));
    assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref(), failure.sdk_message), ("type", Some("trim"), Some("output"), Some("data.trim is not a function".into())));
    let proof = commands::proof(harness.handle(), ticket, None).await.unwrap();
    assert_eq!((proof.at, proof.failed_with_output, proof.output_message_id), ("failed", true, Some(status.message_id)));
    assert_eq!(harness.messages().last().unwrap()["data"], "alpha ,,7,nested,tail");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_status_waits_for_the_live_diagnostic_publication() {
    let server = serve("500 Internal Server Error", r#"{"error":"Synthetic publication failure"}"#, true).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let gate = commands::hold_publication(&ticket);
    harness.execute(&ticket).await;
    server.requested(1).await;
    server.release();
    bounded(gate.reached.notified()).await;
    assert_eq!(with_store(harness.state(), |store| store.generation_status(&ticket)).unwrap().phase, Phase::Failed);
    let requested = ticket.clone();
    let app = harness.handle();
    let mut read = tokio::spawn(async move { commands::status(app, requested, None).await });
    tokio::select! {
        biased;
        result = &mut read => panic!("terminal status escaped before its diagnostic: {result:?}"),
        _ = bounded(gate.observed.notified()) => {}
    }
    assert!(!read.is_finished());
    gate.release.notify_one();
    let status = bounded(read).await.unwrap().unwrap();
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.failure.unwrap().sdk_message.as_deref(), Some("Synthetic publication failure"));
    assert!(status.diagnostics_available);
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparation_failure_is_terminal_without_dispatch_or_output() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup(&server.origin, json!({}), Some(json!([
        {"role":"user", "data":"<|endoftext|>", "chatId":"synthetic-special-token"}
    ])));
    let ticket = harness.reserve().await;
    let status = harness.execute(&ticket).await;
    assert_eq!((status.phase, status.dispatch, status.output), (Phase::Failed, RouteDispatch::None, RouteOutput::None));
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()),
        ("tokenizer", Some("disallowed_special_token"), Some("preparation")));
    assert!(!status.preparation_ready && !status.diagnostics_available);
    assert_eq!(harness.execute(&ticket).await.phase, Phase::Failed);
    assert_eq!(server.requests(), 0);
    assert_eq!(harness.messages().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_terminal_ticket_is_readable_without_the_host_registry() {
    let server = serve("200 OK", &reply(json!("Persisted terminal reply.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, json!({
        "lowLevelAccess":true,
        "triggerscript":[{"type":"output","conditions":[],"effect":[{"type":"sendAIprompt"}]}]
    }));
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let completed = harness.settled(&ticket).await;
    bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
    commands::forget_host(&ticket);
    let status = harness.status(&ticket).await;
    assert!(status.resend_chat && status.follow_up.is_none());
    assert_eq!((status.character_id.as_str(), status.conversation_id.as_str(), status.phase),
        ("character", "conversation", Phase::Completed));
    let proof = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
    assert_eq!(proof.output_message_id, Some(completed.message_id));
    assert_eq!(harness.execute(&ticket).await.phase, Phase::Completed);
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cana_cancel_during_the_provider_wait_records_each_reason() {
    for name in ["user", "edit", "plugin", "authority", "lifecycle"] {
        let reason: CancelReason = serde_json::from_value(json!(name)).unwrap();
        let server = serve("200 OK", &reply(json!("Never delivered.")), true).await;
        let harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        server.requested(1).await;
        assert_eq!(harness.issued(&ticket).await.dispatch, RouteDispatch::Issued, "{name}");
        let cancelled = commands::cancel(harness.handle(), ticket.clone(), reason).await.unwrap();
        assert_eq!(cancelled.cancel_decision, Some(reason), "{name}");
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase.clone(), status.cancel_decision, status.output), (Phase::Cancelled, Some(reason), RouteOutput::None), "{name}");
        assert_eq!(serde_json::to_value(&status).unwrap()["cancelDecision"], name);
        server.closed_by_client(1).await;
        assert_eq!(server.requests(), 1, "{name}");
    }
}

// A cancellation before execute and a start trigger's `stopSending` both end the send Cancelled before a request, and
// neither status carries a cancel reason; `stopped` names the stop, which the route records as the TS stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canb_cancel_before_execute_sends_no_request() {
    let stop = json!({"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"v2StopPromptSending","indent":0}]}]});
    for stopped in [false, true] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, if stopped { stop.clone() } else { json!({}) });
        let ticket = harness.reserve().await;
        if !stopped {
            let cancelled = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!((cancelled.phase, cancelled.stopped), (Phase::Cancelled, false));
        }
        let executed = harness.execute(&ticket).await;
        assert_eq!((executed.phase, executed.cancel_decision, executed.stopped), (Phase::Cancelled, None, stopped), "{stopped}");
        bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
        let status = harness.status(&ticket).await;
        assert_eq!((status.dispatch, status.output, status.stopped, server.requests()), (RouteDispatch::None, RouteOutput::None, stopped, 0), "{stopped}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_maintenance_during_the_provider_wait_cancels_without_holding_admission() {
    let server = serve("200 OK", &reply(json!("Never delivered.")), true).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    server.requested(1).await;
    harness.issued(&ticket).await;
    let app = harness.handle();
    // Maintenance drains admitted operations first, so it returns only if the owner holds none across the wait.
    let maintenance = bounded(tokio::task::spawn_blocking(move || app.state::<PersistentStoreState>().acquire_raw_capture().unwrap())).await.unwrap();
    server.closed_by_client(1).await;
    drop(maintenance);
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.cancel_decision, status.output), (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteOutput::None));
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renderer_document_reset_during_the_provider_wait_keeps_the_owner_and_its_listing() {
    for overlap in [false, true] {
        let server = serve("200 OK", &reply(json!("Delivered after reset.")), true).await;
        let harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        server.requested(1).await;
        harness.issued(&ticket).await;
        let checked = commands::maintenance_checks(&ticket);
        let blocker = overlap.then(|| harness.state().admit_renderer_operation().unwrap());
        let app = harness.handle();
        let reset = tokio::task::spawn_blocking(move || app.state::<PersistentStoreState>().reset_renderer_session().unwrap());
        if overlap {
            bounded(async { while !harness.state().maintenance_active() { tokio::task::yield_now().await; } }).await;
            // Deliver the response while reset is still draining a renderer operation.
            server.release();
            bounded(async { while !harness.state().native_job_waiting_for_reset() { tokio::task::yield_now().await; } }).await;
            assert!(!reset.is_finished());
        }
        drop(blocker);
        bounded(reset).await.unwrap();
        if !overlap {
            bounded(async { while commands::maintenance_checks(&ticket) == checked { tokio::task::yield_now().await; } }).await;
            commands::forget_host(&ticket);
            let listed = commands::active(harness.handle()).await.unwrap();
            assert_eq!(listed.iter().map(|status| (&status.ticket, status.character_id.as_str(), status.conversation_id.as_str(), &status.phase)).collect::<Vec<_>>(),
                [(&ticket, "character", "conversation", &Phase::Running)]);
            server.release();
        }
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.cancel_decision), (Phase::Completed, None), "overlap={overlap}");
        assert_eq!((server.requests(), server.dropped()), (1, 0));
        let rows = harness.messages();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.last().unwrap()["data"], "Delivered after reset.");
        assert!(harness.active().await.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proof_at_issued_names_only_the_pre_dispatch_units() {
    let mut messages = fixture()["messages"].clone();
    messages[2].as_object_mut().unwrap().remove("chatId");
    let server = serve("200 OK", &reply(json!("After the proof.")), true).await;
    let harness = setup(&server.origin, json!({}), Some(messages));
    let original = harness.lease(harness.revision());
    let ticket = harness.reserve().await;
    let witness = commands::capture_witness(harness.handle(), ticket.clone(), serde_json::from_value(original.clone()).unwrap(), vec![2]).await.unwrap();
    let witness = serde_json::to_value(&witness).unwrap();
    assert_eq!(witness["rows"], json!([{ "originalIndex": 2, "rowHash": witness["rows"][0]["rowHash"], "idState": "missing" }]));
    harness.execute(&ticket).await;
    server.requested(1).await;
    assert_eq!(harness.issued(&ticket).await.phase, Phase::Running);
    let current = harness.lease(harness.revision());
    // The witness and both leases cross IPC back unchanged.
    let input: NormalizationInput = serde_json::from_value(json!({ "witness": witness, "original": original, "current": current })).unwrap();
    let proof = commands::proof(harness.handle(), ticket.clone(), Some(input)).await.unwrap();
    assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.output_message_id.clone()), ("issued", affected_keys(), None));
    assert!(proof.receipts.normalization.is_some() && proof.receipts.output.is_none() && !proof.mapping_unavailable && !proof.failed_with_output);
    assert_effect_receipts(&proof);
    let deltas = serde_json::to_value(proof.id_deltas.clone().unwrap()).unwrap();
    let assigned = harness.messages()[2]["chatId"].as_str().unwrap().to_owned();
    assert_eq!(deltas, json!([{ "originalIndex": 2, "currentIndex": 2, "originalRowHash": deltas[0]["originalRowHash"], "originalIdState": "missing", "assignedId": assigned }]));
    let unmapped = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
    assert_eq!((unmapped.id_deltas, unmapped.mapping_unavailable), (None, true));

    server.release();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    let terminal = commands::proof(harness.handle(), ticket, None).await.unwrap();
    assert_effect_receipts(&terminal);
    assert_eq!((terminal.at, terminal.affected_unit_keys), ("completed", affected_keys()));
    assert!(terminal.receipts.output.is_some() && terminal.output_message_id.is_some());
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn variable_receipts_reach_issued_failed_and_cancelled_command_proofs() {
    use super::{inputs::PreparationError, operation::Start, preparation_effects::preparation_variables};
    use crate::persistent_store::generation::{DispatchClaim, TerminalDecision};
    use risunest_ir::{stage::Effect, Budget, Limits, Text, Value as Ir};
    // A variable receipt names the variables and session metadata units it may have written.
    let variable_keys = [r#"["conversation","character","conversation","scriptstate"]"#,
        r#"["conversation","character","conversation","note"]"#, r#"["conversation","character","conversation","lastMemory"]"#];
    for written in [false, true] {
        for (disposition, memory) in [("issued", Some("Synthetic proof memory.")), ("issued", None),
            ("failed", None), ("cancelled", Some("Synthetic proof memory."))] {
            let mut messages = fixture()["messages"].clone();
            messages[2].as_object_mut().unwrap().remove("chatId");
            let harness = setup("http://localhost", json!({}), Some(messages));
            let original = harness.lease(harness.revision());
            let ticket = harness.reserve().await;
            let witness = commands::capture_witness(harness.handle(), ticket.clone(),
                serde_json::from_value(original.clone()).unwrap(), vec![2]).await.unwrap();
            let witness = serde_json::to_value(witness).unwrap();
            let (mut expected_keys, expected_receipts, variable_receipt) = with_store_mut(harness.state(), |store| {
                let owner = match store.generation_start_preparation(&ticket)? {
                    Start::Started { owner, .. } => owner,
                    other => panic!("{other:?}"),
                };
                store.generation_ensure_history_ids(&owner).unwrap();
                let snapshot = store.generation_owned_preparation_snapshot(&owner)?.unwrap();
                let budget = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 18,
                    max_values: 1 << 16, max_depth: 128, max_work: 1 << 20 },
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
                let effects = if written { vec![Effect::ChatVariable {
                    name: Text::from_str("__internal_ka_synthetic", &budget).unwrap(),
                    value: Ir::Text(Text::from_str("true", &budget).unwrap()),
                }] } else { Vec::new() };
                let (plan, converted) = preparation_variables(&snapshot, &effects);
                converted.unwrap();
                let revision = store.revision()?;
                let before = store.generation_effects_evidence(&ticket)?;
                assert!(before.is_none());
                if disposition == "failed" {
                    let status = store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan)?;
                    assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(PreparationError::ContextLimit)));
                    assert_eq!(store.revision()?, revision + i64::from(written));
                } else {
                    let lifecycle = uuid::Uuid::new_v4().to_string();
                    store.generation_mark_ready_owned(&owner, &lifecycle)?;
                    store.generation_send_variables(&owner, &lifecycle, &plan)?;
                    assert_eq!(store.revision()?, revision + i64::from(written));
                    store.generation_send_variables(&owner, &lifecycle, &plan)?;
                    assert_eq!(store.revision()?, revision + i64::from(written));
                    let marker = memory.map(|text| json!(text));
                    store.generation_send_memory(&owner, &lifecycle, marker.as_ref().map(Some))?;
                    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle)?, DispatchClaim::Issued { .. }));
                    if disposition == "cancelled" {
                        store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User })?;
                    }
                }
                let evidence = store.generation_effects_evidence(&ticket)?.unwrap();
                let mut expected_keys = vec![r#"["root","statics"]"#.into(), r#"["character","character","lastInteraction"]"#.into()];
                if written { expected_keys.extend(variable_keys.into_iter().map(String::from)); }
                if memory.is_some() { expected_keys.push(r#"["conversation","character","conversation","lastMemory"]"#.into()); }
                let expected_receipts = 1 + usize::from(written) + usize::from(memory.is_some());
                assert_eq!(evidence.affected_unit_keys, expected_keys);
                assert_eq!(evidence.receipts.len(), expected_receipts);
                let variable_receipt = if written {
                    let durable: (String, String, i64) = store.library_rows().query_row(
                        "SELECT request_id,digest,revision FROM lww_requests WHERE revision=?1", [revision + 1],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                    assert_eq!(evidence.receipts[1].revision, revision + 1);
                    assert_eq!((&evidence.receipts[1].request_id, &evidence.receipts[1].digest, evidence.receipts[1].revision),
                        (&durable.0, &durable.1, durable.2));
                    assert_ne!(durable.0, evidence.receipts[0].request_id);
                    if memory.is_some() { assert_ne!(durable.0, evidence.receipts[2].request_id); }
                    Some(json!({ "requestId": durable.0, "intentDigest": durable.1, "receiptRevision": durable.2 }))
                } else { None };
                let conversation = store.read_conversation("character", "conversation", None)?.unwrap().value;
                if written { assert_eq!(conversation["scriptstate"]["$__internal_ka_synthetic"], "true"); }
                else { assert!(conversation["scriptstate"]["$__internal_ka_synthetic"].is_null()); }
                Ok((expected_keys, expected_receipts, variable_receipt))
            }).unwrap();
            let revision = harness.revision();
            let current = harness.lease(revision);
            let input = serde_json::from_value(json!({ "witness": witness, "original": original, "current": current })).unwrap();
            let proof = commands::proof(harness.handle(), ticket.clone(), Some(input)).await.unwrap();
            expected_keys.push(messages_key());
            assert!(!proof.mapping_unavailable);
            assert_eq!(proof.id_deltas.as_ref().unwrap().len(), 1);
            assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.receipts.effects.len()),
                (disposition, expected_keys, expected_receipts));
            assert!(proof.receipts.output.is_none() && proof.output_message_id.is_none());
            if let Some(receipt) = variable_receipt {
                assert_eq!(proof.receipts.effects[1], receipt);
            }
            assert_effect_receipts(&proof);
            let repeated = commands::proof(harness.handle(), ticket, None).await.unwrap();
            assert_eq!(repeated.receipts.effects, proof.receipts.effects);
            assert_eq!(harness.revision(), revision);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_proof_names_the_reply_units_without_a_pre_dispatch_variable_receipt() {
    use super::{operation::{Checkpoint, Start}, preparation_effects::buffered_response_variables};
    use crate::persistent_store::generation::{DispatchClaim, OutputInfo, TerminalDecision};
    use risunest_ir::{stage::Effect, Text, Value as Ir};
    use risunest_prompt::response::ResponseEffect;

    let harness = setup("http://localhost", json!({}), None);
    let ticket = harness.reserve().await;
    let owner = with_store_mut(harness.state(), |store| {
        let Start::Started { owner, .. } = store.generation_start_preparation(&ticket)? else { panic!("preparing owner") };
        store.generation_ensure_history_ids(&owner).unwrap();
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle)?;
        store.generation_send_variables(&owner, &lifecycle, &Default::default())?;
        store.generation_send_memory(&owner, &lifecycle, None)?;
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle)?, DispatchClaim::Issued { .. }));
        Ok(owner)
    }).unwrap();
    let issued = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
    let variables = r#"["conversation","character","conversation","scriptstate"]"#;
    let note = r#"["conversation","character","conversation","note"]"#;
    assert_eq!(issued.at, "issued");
    assert!(!issued.affected_unit_keys.iter().any(|key| key == variables || key == note));
    let revision = with_store_mut(harness.state(), |store| {
        let snapshot = store.generation_owned_preparation_snapshot(&owner)?.unwrap();
        let budget = super::ollama_decode::tests::budget(&super::ollama_decode::Cancellation::new());
        let plan = buffered_response_variables(&snapshot, vec![ResponseEffect::Conversation(Effect::ChatVariable {
            name: Text::from_str("mood", &budget).unwrap(),
            value: Ir::Text(Text::from_str("bright", &budget).unwrap()),
        })]).unwrap();
        let reply = Checkpoint { sequence: 1, text: "Synthetic stored reply.".into() };
        let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
            max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new() };
        store.generation_output_commit(&owner, &reply, &plan, &info)?;
        store.generation_settle_owned(&owner, TerminalDecision::Normal { sequence: 1,
            output_hash: risunest_sync_wire::hash(reply.text.as_bytes()), follow_up: None, resend_chat: false })?;
        store.revision()
    }).unwrap();
    let terminal = commands::proof(harness.handle(), ticket, None).await.unwrap();
    assert_eq!((terminal.at, terminal.revision), ("completed", revision));
    assert!(terminal.affected_unit_keys.contains(&messages_key()));
    assert!(terminal.affected_unit_keys.iter().any(|key| key == variables));
    assert!(terminal.affected_unit_keys.iter().any(|key| key == note));
    assert!(terminal.receipts.output.is_some());
    assert_eq!(harness.conversation()["scriptstate"]["$mood"], "bright");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_after_observes_dispatch_between_two_renderer_calls() {
    let server = serve("200 OK", &reply(json!("After observation.")), true).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let before = harness.status(&ticket).await;
    harness.execute(&ticket).await;
    server.requested(1).await;
    let current = harness.issued(&ticket).await;
    assert_eq!(current.dispatch, RouteDispatch::Issued);
    // Keep the reply held: there is no later phase change to rescue a missed dispatch.
    let waiting = commands::observe_status_wait(&ticket);
    let observed = tokio::select! {
        biased;
        _ = waiting.notified() => panic!("missed dispatch change and entered long poll"),
        result = bounded(commands::status_after(harness.handle(), ticket.clone(), Some(commands::MAX_STATUS_WAIT_MS), Some((&before).into()))) => result.unwrap(),
    };
    assert_eq!((observed.phase, observed.dispatch), (Phase::Running, RouteDispatch::Issued));
    assert_eq!(server.requests(), 1);
    server.release();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_restart_after_issued_reports_interrupted_and_never_redispatches() {
    const CHILD: &str = "RISUNEST_COMMAND_RESTART_ROOT";
    const TICKET: &str = "RISUNEST_COMMAND_RESTART_TICKET";
    if let Some(root) = std::env::var_os(CHILD) {
        let store = PersistentStore::open(std::path::Path::new(&root)).unwrap();
        let revision = store.revision().unwrap();
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        commands::host_init(USER_AGENT).unwrap();
        let ticket: Ticket = serde_json::from_str(&std::env::var(TICKET).unwrap()).unwrap();
        // Restart can retry the active list before installing the guard and reading status.
        for _ in 0..2 {
            let active = commands::active(app.handle().clone()).await.unwrap();
            assert_eq!(active.len(), 1);
            let status = &active[0];
            assert_eq!((&status.ticket, &status.phase, status.dispatch, status.output),
                (&ticket, &Phase::Running, RouteDispatch::Issued, RouteOutput::None));
            assert!(!status.streaming);
            assert_eq!(with_store(app.state(), |store| store.revision()).unwrap(), revision);
        }
        let status = commands::status(app.handle().clone(), ticket.clone(), None).await.unwrap();
        assert_eq!((status.phase, status.dispatch, status.character_id.as_str(), status.conversation_id.as_str()),
            (Phase::Interrupted, RouteDispatch::Uncertain, "character", "conversation"));
        assert!(!status.diagnostics_available);
        assert!(commands::active(app.handle().clone()).await.unwrap().is_empty());
        let proof = commands::proof(app.handle().clone(), ticket.clone(), None).await.unwrap();
        assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.output_message_id.clone()), ("interrupted", effect_keys(), None));
        assert_effect_receipts(&proof);
        assert_eq!(commands::execute(app.handle().clone(), ticket,).await.unwrap().phase, Phase::Interrupted);
        return;
    }
    let server = serve("200 OK", &reply(json!("Lost reply.")), true).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let requested = ticket.clone();
    let app = harness.handle();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let worker = std::thread::spawn(move || {
        // Dropping this runtime stops the command supervisor and its owner without cancelling the journal.
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        runtime.block_on(async {
            commands::execute(app, requested).await.unwrap();
            stopped.await.unwrap();
        });
    });
    server.requested(1).await;
    harness.issued(&ticket).await;
    stop.send(()).unwrap();
    bounded(tokio::task::spawn_blocking(move || worker.join().unwrap())).await.unwrap();
    server.closed_by_client(1).await;
    commands::forget_host(&ticket);
    let executable = std::env::current_exe().unwrap();
    let name = format!("{}::command_restart_after_issued_reports_interrupted_and_never_redispatches", module_path!().split_once("::").unwrap().1);
    let root = harness._directory.path().to_owned();
    let encoded = serde_json::to_string(&ticket).unwrap();
    let child = bounded(tokio::task::spawn_blocking(move || std::process::Command::new(executable)
        .args(["--exact", &name, "--nocapture"]).env(CHILD, root).env(TICKET, encoded).status().unwrap())).await.unwrap();
    assert!(child.success(), "restarted command process failed: {child}");
    assert_eq!(server.requests(), 1);
    assert_eq!(harness.messages().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_listing_does_not_retarget_an_old_ticket_to_a_replacement_library() {
    let server = serve("200 OK", &reply(json!("Discarded old-library reply.")), true).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    server.requested(1).await;
    harness.issued(&ticket).await;
    let original = with_store(harness.state(), |store| store.generation_target(&ticket)).unwrap();
    let port = commands::attach_test_host_port(&ticket);
    let consumer = uuid::Uuid::new_v4();
    let exchange = || commands::host_exchange(harness.handle(), ticket.clone(), consumer.to_string(), false, None, None, None);
    assert_eq!(serde_json::to_value(exchange().await.unwrap()).unwrap(), json!({ "state": "idle" }));
    with_store_mut(harness.state(), |store| {
        let fixture = fixture();
        let mut character = fixture["character"].clone();
        let mut conversation = fixture["conversation"].clone();
        conversation["message"] = fixture["messages"].clone();
        character["chats"] = json!([conversation]);
        let stage = store.replace_begin()?;
        store.replace_put_root(&stage.staging_id, &fixture["root"])?;
        store.replace_put_presets(&stage.staging_id, &[fixture["preset"].clone()])?;
        store.replace_add_characters(&stage.staging_id, &[character])?;
        store.replace_commit(&stage.staging_id, Some(store.revision()?))?;
        assert_ne!(store.library_identity()?, original.library_identity);
        Ok(())
    }).unwrap();
    assert_eq!(serde_json::to_value(exchange().await.unwrap()).unwrap(), json!({ "state": "closed" }));
    let retired = port.exchange(consumer, false, None, None, Duration::ZERO).await.unwrap();
    assert_eq!(serde_json::to_value(retired).unwrap(), json!({ "state": "closed" }));
    commands::forget_host(&ticket);
    assert!(harness.active().await.is_empty());
    assert_eq!(with_store(harness.state(), |store| store.generation_target(&ticket)).unwrap(), original);
    server.release();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Stale);
    assert!(commands::proof(harness.handle(), ticket, None).await.is_err());
    assert_eq!((server.requests(), harness.messages().len()), (1, 3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_preparation_admission_wakes_a_concurrent_terminal_reader() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let gate = commands::hold_preparation(&ticket);
    let publication = commands::hold_publication(&ticket);
    let app = harness.handle();
    let requested = ticket.clone();
    let execute = tokio::spawn(async move { commands::execute(app, requested).await });
    bounded(gate.reached.notified()).await;
    let maintenance = harness.state().acquire_raw_capture().unwrap();
    gate.release.notify_one();
    // The actual store admission rejects preparation while maintenance owns the gate.
    bounded(gate.failed.notified()).await;
    drop(maintenance);
    assert!(with_store(harness.state(), |store| store.generation_execution(&ticket)).unwrap().is_none());
    let app = harness.handle();
    let requested = ticket.clone();
    let mut cancel = tokio::spawn(async move { commands::cancel(app, requested, CancelReason::User).await });
    tokio::select! {
        biased;
        result = &mut cancel => panic!("terminal publication escaped preparation: {result:?}"),
        _ = bounded(publication.observed.notified()) => {}
    }
    gate.release_failure.notify_one();
    assert!(bounded(execute).await.unwrap().is_err());
    let status = bounded(cancel).await.unwrap().unwrap();
    assert_eq!((status.phase, status.dispatch, status.cancel_decision), (Phase::Cancelled, RouteDispatch::None, None));
    assert_eq!((server.requests(), harness.messages().len()), (0, 3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_execute_caller_before_preparation_releases_its_publication_claim() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let gate = commands::hold_preparation(&ticket);
    let publication = commands::hold_publication(&ticket);
    let app = harness.handle();
    let requested = ticket.clone();
    let execute = tokio::spawn(async move { commands::execute(app, requested).await });
    bounded(gate.reached.notified()).await;
    let app = harness.handle();
    let requested = ticket.clone();
    let mut cancel = tokio::spawn(async move { commands::cancel(app, requested, CancelReason::User).await });
    tokio::select! {
        biased;
        result = &mut cancel => panic!("terminal publication escaped preparation: {result:?}"),
        _ = bounded(publication.observed.notified()) => {}
    }
    execute.abort();
    assert!(bounded(execute).await.unwrap_err().is_cancelled());
    let status = bounded(cancel).await.unwrap().unwrap();
    assert_eq!((status.phase, status.dispatch), (Phase::Cancelled, RouteDispatch::None));
    assert_eq!(server.requests(), 0);
}

// The preparation's own start trigger writes this variable in the prefix that completion commits.
fn prefix_trigger() -> Value {
    json!({"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"v2SetVar","operator":"=","var":"ownedPrefix","valueType":"value","value":"kept","indent":0}]}]})
}

fn interaction_keys() -> Vec<String> { effect_keys()[..2].to_vec() }

fn prefixed(harness: &Harness) -> bool { harness.conversation()["scriptstate"].get("$ownedPrefix").is_some() }

fn spawn_execute(harness: &Harness, ticket: &Ticket) -> tokio::task::JoinHandle<StoreResult<RouteStatus>> {
    let (app, ticket) = (harness.handle(), ticket.clone());
    tokio::spawn(async move { commands::execute(app, ticket).await })
}

// Drops the execute caller where it waits; its drop has run once the task reports the cancellation.
async fn abandon(execute: tokio::task::JoinHandle<StoreResult<RouteStatus>>) {
    execute.abort();
    assert!(bounded(execute).await.unwrap_err().is_cancelled());
}

fn preparation_control(harness: &Harness, ticket: &Ticket) -> Cancellation {
    let scope = with_store(harness.state(), |store| owner::scope(store)).unwrap();
    owner::preparation_control(&scope, ticket).expect("a registered preparing lifecycle").1
}

// Holds the preparation worker's first step, after normalization; the caller of `execute` is still attached.
async fn hold_worker(harness: &Harness, ticket: &Ticket) -> (tokio::task::JoinHandle<StoreResult<RouteStatus>>, Cancellation, GateRegistration, std::sync::mpsc::Sender<()>) {
    let segment = commands::hold_segment(ticket, 1, false);
    let execute = spawn_execute(harness, ticket);
    bounded(segment.reached.notified()).await;
    let control = preparation_control(harness, ticket);
    let (registration, entered, release) = gate_service_step(&control, 0, false);
    segment.release(false);
    bounded(entered).await.unwrap();
    (execute, control, registration, release)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dup_execute_during_preparation_starts_no_second_owner_and_keeps_the_first_publication() {
    let server = serve("500 Internal Server Error", r#"{"error":"Synthetic duplicate failure"}"#, false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let segment = commands::hold_segment(&ticket, 1, false);
    let first = spawn_execute(&harness, &ticket);
    bounded(segment.reached.notified()).await;
    let second = harness.execute(&ticket).await;
    assert_eq!((second.phase, second.dispatch), (Phase::Running, RouteDispatch::None));
    segment.release(false);
    assert_eq!(bounded(first).await.unwrap().unwrap().ticket, ticket);
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.failure.unwrap().sdk_message.as_deref(), Some("Synthetic duplicate failure"));
    assert!(status.diagnostics_available);
    assert_eq!(server.requests(), 1);
}

// A failed read of whether the abandoned begin started anything decides nothing; a later read still returns the ticket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoning_execute_before_begin_starts_nothing_and_leaves_the_ticket_executable() {
    for unread in [false, true] {
        let server = serve("200 OK", &reply(json!("After the abandoned begin.")), false).await;
        let harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve().await;
        let segment = commands::hold_segment(&ticket, 0, false);
        let execute = spawn_execute(&harness, &ticket);
        bounded(segment.reached.notified()).await;
        abandon(execute).await;
        if unread { commands::fail_absence_read(&ticket); }
        segment.release(false);
        // Bounded here, so a ticket kept claimed fails this assertion rather than the progress guard.
        let ended = tokio::time::timeout(Duration::from_secs(30), async {
            while !commands::reserved(&ticket) && !commands::finished(&ticket) { tokio::task::yield_now().await; }
        }).await;
        assert!(ended.is_ok() && commands::reserved(&ticket), "unread={unread}");
        let status = harness.status(&ticket).await;
        assert_eq!((status.phase, status.dispatch, status.cancel_decision), (Phase::Reserved, RouteDispatch::None, None), "unread={unread}");
        assert!(with_store(harness.state(), |store| store.generation_preparing(&ticket)).unwrap().is_none());
        harness.execute(&ticket).await;
        assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed, "unread={unread}");
        assert_eq!(server.requests(), 1, "unread={unread}");
    }
}

// Abandonment hard-stops preparation from the caller's drop: before the prefix nothing of it commits, after the prefix
// it is kept but never promoted, and nothing dispatches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoning_execute_during_preparation_hard_stops_it_without_dispatch() {
    for cut in ["normalization", "worker", "prefix"] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
        let ticket = harness.reserve().await;
        let (execute, control, segment, step) = if cut == "worker" {
            let (execute, control, registration, release) = hold_worker(&harness, &ticket).await;
            (execute, control, None, Some((registration, release)))
        } else {
            let segment = commands::hold_segment(&ticket, if cut == "prefix" { 2 } else { 1 }, true);
            let execute = spawn_execute(&harness, &ticket);
            bounded(segment.reached.notified()).await;
            (execute, preparation_control(&harness, &ticket), Some(segment), None)
        };
        abandon(execute).await;
        assert!(control.is_cancelled(), "{cut}");
        if let Some(segment) = segment { segment.release(false); }
        if let Some((_registration, release)) = step { release.send(()).unwrap(); }
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase.clone(), status.cancel_decision, status.dispatch, status.preparation_ready),
            (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None, false), "{cut}");
        assert_eq!(prefixed(&harness), cut == "prefix", "{cut}");
        let proof = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
        assert_eq!((proof.at, proof.affected_unit_keys.clone()), ("cancelled", if cut == "prefix" { effect_keys() } else { interaction_keys() }), "{cut}");
        assert_effect_receipts(&proof);
        assert_eq!(server.requests(), 0, "{cut}");
    }
}

// A read while an abandoned preparation's worker still runs settles nothing: the worker's driver still holds the
// lifecycle, and the stop ends the preparation once the worker returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_while_an_abandoned_preparation_worker_runs_leaves_it_running() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
    let ticket = harness.reserve().await;
    let publication = commands::hold_publication(&ticket);
    let (execute, control, _registration, release) = hold_worker(&harness, &ticket).await;
    abandon(execute).await;
    assert!(control.is_cancelled());
    let app = harness.handle();
    let requested = ticket.clone();
    let mut read = tokio::spawn(async move { commands::status(app, requested, None).await });
    // A read that settled the record would wait for the supervisor's publication.
    tokio::select! {
        biased;
        result = &mut read => assert!(matches!(&result, Ok(Ok(status)) if status.phase == Phase::Running && status.dispatch == RouteDispatch::None),
            "{result:?}"),
        _ = bounded(publication.observed.notified()) => panic!("a read settled the preparation its worker still runs"),
    }
    publication.release.notify_one();
    release.send(()).unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None));
    assert!(!prefixed(&harness));
    assert_eq!(server.requests(), 0);
}

// A caller that leaves while the preparation's first step waits for the only blocking thread stops that step before it
// starts, and the preparation ends as the caller's cancellation.
#[test]
fn abandoning_execute_while_the_preparation_step_is_queued_never_starts_it() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(1).enable_all().build().unwrap();
    runtime.block_on(async {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
        let ticket = harness.reserve().await;
        let segment = commands::hold_segment(&ticket, 1, false);
        let execute = spawn_execute(&harness, &ticket);
        bounded(segment.reached.notified()).await;
        let control = preparation_control(&harness, &ticket);
        let (_admission, admitted, admit) = super::preparation_owner::tests::gate_service_admission(&control, 0);
        let (_queued, queued) = super::preparation_owner::tests::observe_service_queued(&control);
        // Released in advance, so a step that ever starts only records that it did.
        let (_step, mut started, start) = gate_service_step(&control, 0, false);
        start.send(()).unwrap();
        segment.release(false);
        bounded(admitted).await.unwrap();
        // The only blocking thread is taken before the step is spawned, so the step waits in the queue.
        let (occupied, blocked) = tokio::sync::oneshot::channel();
        let (unblock, wait) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            occupied.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(30)).unwrap();
        });
        bounded(blocked).await.unwrap();
        admit.send(()).unwrap();
        bounded(queued).await.unwrap();
        abandon(execute).await;
        // A command read would wait behind the blocker too, so the record is read directly.
        assert_eq!(with_store(harness.state(), |store| store.generation_status(&ticket)).unwrap().phase, Phase::Running);
        unblock.send(()).unwrap();
        bounded(blocker).await.unwrap();
        let status = harness.settled(&ticket).await;
        assert!(started.try_recv().is_err(), "the queued step started after its caller left");
        assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None));
        assert!(!prefixed(&harness));
        assert_eq!(server.requests(), 0);
    });
}

fn generation_journal(store: &PersistentStore) -> Value {
    serde_json::from_str(&store.device_store().unwrap().connection().query_row(
        "SELECT value FROM device_settings WHERE key='native-generation-journal-v1'", [], |row| row.get::<_, String>(0)).unwrap()).unwrap()
}

fn variables_attempt(journal: &Value) -> Option<&Value> {
    journal["journal"]["records"].as_object().unwrap().values().map(|record| &record["attempt"])
        .find(|attempt| attempt["kind"] == json!({"Effect": {"effect": "Variables"}}))
}

// The prefix's variables commit is interrupted inside its held commit and its intent quarantined, so its receipt stays
// unknown to every later read.
fn interrupt_variables_offer(store: &mut PersistentStore, work: &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()> {
    use crate::persistent_store::lww::BEFORE_HELD_COMMIT;
    struct Disarm;
    impl Drop for Disarm { fn drop(&mut self) { BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take()); } }
    fn arm(observer: std::rc::Rc<PersistentStore>) {
        BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            if variables_attempt(&generation_journal(&observer)).is_some() { panic!("synthetic interrupted variables offer"); }
            arm(observer);
        })));
    }
    let _disarm = Disarm;
    arm(std::rc::Rc::new(store.open_native_job_store().unwrap()));
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(store))).is_err(), "the variables offer was not interrupted");
    let request = variables_attempt(&generation_journal(store)).expect("a pending variables attempt")["request_id"].as_str().unwrap().to_owned();
    store.device_store().unwrap().connection().execute(
        "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,3,'synthetic',1)", [request]).unwrap();
    Err(crate::persistent_store::StoreError::Validation { message: "synthetic-interrupted-offer".into() })
}

fn switch_binding(store: &mut PersistentStore) {
    use crate::persistent_store::{lww, sync_selection::{BindingSelectionChange, SyncTarget}};
    let selection = store.external_selection().unwrap();
    store.lww_switch_target(&lww::Header { binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() },
        &BindingSelectionChange { expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(), target: SyncTarget::None,
            library_id: None, target_id: None, inspection_id: None, initial_publication: false }).unwrap();
}

// An unknown receipt of the prefix's variables commit keeps the claim and the owner: the caller hears the error, status
// reports the pending commit, a second execute starts nothing, and nothing decides the receipt until a binding switch
// leaves the record Stale.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_prefix_receipt_keeps_the_claim_and_owner_until_a_binding_switch() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
    let ticket = harness.reserve().await;
    commands::wrap_segment(&ticket, 2, Box::new(interrupt_variables_offer));
    let first = bounded(commands::execute(harness.handle(), ticket.clone())).await;
    assert!(first.is_err(), "{first:?}");
    assert!(!commands::reserved(&ticket));
    let scope = with_store(harness.state(), |store| owner::scope(store)).unwrap();
    assert!(owner::registered(&scope, &ticket));
    let unresolved = || with_store(harness.state(), |store| Ok((store.revision()?, generation_journal(store),
        store.read_conversation("character", "conversation", None)?.unwrap().value))).unwrap();
    let before = unresolved();
    assert!(variables_attempt(&before.1).is_some());
    let read = commands::status(harness.handle(), ticket.clone(), None).await;
    assert!(matches!(&read, Ok(status) if status.phase == Phase::Running && status.pending_commit && status.dispatch == RouteDispatch::None), "{read:?}");
    let again = bounded(commands::execute(harness.handle(), ticket.clone())).await;
    assert!(matches!(&again, Ok(status) if status.phase == Phase::Running && status.pending_commit), "{again:?}");
    assert!(!commands::reserved(&ticket));
    assert!(owner::registered(&scope, &ticket));
    assert_eq!(unresolved(), before);
    assert!(!prefixed(&harness));
    with_store_mut(harness.state(), |store| { switch_binding(store); Ok(()) }).unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.dispatch), (Phase::Stale, RouteDispatch::None));
    assert!(!prefixed(&harness));
    assert_eq!(server.requests(), 0);
}

// Acceptance and abandonment linearize at the offer: a caller lost after accepting leaves the owner running, one lost
// before accepting dispatches nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ready_offer_dispatches_only_after_the_caller_accepts_it() {
    for accepted in [false, true] {
        let server = serve("200 OK", &reply(json!("Accepted reply.")), true).await;
        let harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve().await;
        let gate = commands::hold_handoff(&ticket, accepted);
        let execute = spawn_execute(&harness, &ticket);
        bounded(gate.reached.notified()).await;
        // An accepted owner dispatches while its caller is still held, so the drop below meets a live request.
        if accepted { server.requested(1).await; }
        abandon(execute).await;
        server.release();
        let status = harness.settled(&ticket).await;
        let expected = if accepted { (Phase::Completed, None, RouteDispatch::Issued, 1) } else { (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None, 0) };
        assert_eq!((status.phase.clone(), status.cancel_decision, status.dispatch, server.requests()), expected, "accepted={accepted}");
        assert!(status.preparation_ready);
        let proof = commands::proof(harness.handle(), ticket, None).await.unwrap();
        assert_eq!(proof.affected_unit_keys, if accepted { affected_keys() } else { effect_keys() });
        assert_effect_receipts(&proof);
    }
}

// The first durable reason stays User through a later hard stop, which still ends the preparation before its prefix;
// User alone keeps the prefix the preparation committed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_user_cancel_during_preparation_is_soft_and_a_later_hard_reason_still_stops_it() {
    for hard in [None, Some(CancelReason::Edit), Some(CancelReason::Plugin), Some(CancelReason::Authority), Some(CancelReason::Lifecycle)] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
        let ticket = harness.reserve().await;
        let (execute, control, _registration, release) = hold_worker(&harness, &ticket).await;
        let soft = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        assert_eq!((soft.phase, soft.cancel_decision), (Phase::Running, Some(CancelReason::User)), "{hard:?}");
        assert!(!control.is_cancelled(), "{hard:?}");
        if let Some(reason) = hard {
            let stopped = commands::cancel(harness.handle(), ticket.clone(), reason).await.unwrap();
            assert_eq!(stopped.cancel_decision, Some(CancelReason::User), "{hard:?}");
            assert!(control.is_cancelled(), "{hard:?}");
        }
        release.send(()).unwrap();
        let status = bounded(execute).await.unwrap().unwrap();
        assert_eq!((status.phase.clone(), status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::User), RouteDispatch::None), "{hard:?}");
        assert_eq!(prefixed(&harness), hard.is_none(), "{hard:?}");
        let proof = commands::proof(harness.handle(), ticket, None).await.unwrap();
        assert_eq!((proof.at, proof.affected_unit_keys.clone()), ("cancelled", if hard.is_none() { effect_keys() } else { interaction_keys() }), "{hard:?}");
        assert_effect_receipts(&proof);
        assert_eq!(server.requests(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_maintenance_during_preparation_is_a_lifecycle_cancellation_once_admission_reopens() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
    let ticket = harness.reserve().await;
    let (execute, control, _registration, release) = hold_worker(&harness, &ticket).await;
    let app = harness.handle();
    let maintenance = bounded(tokio::task::spawn_blocking(move || app.state::<PersistentStoreState>().acquire_raw_capture().unwrap())).await.unwrap();
    // The live control hears maintenance while admission is closed to every store attempt.
    bounded(control.cancelled()).await;
    release.send(()).unwrap();
    assert!(bounded(execute).await.unwrap().is_err());
    assert!(!commands::reserved(&ticket));
    drop(maintenance);
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase.clone(), status.cancel_decision, status.dispatch, status.preparation_ready),
        (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None, false));
    assert!(!prefixed(&harness));
    assert_eq!(server.requests(), 0);
}

// A stop first seen once a driver that lost its prefix acknowledgement joined, by maintenance or by the caller leaving,
// leaves the loss to recovery, which settles it Interrupted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_first_seen_after_a_lost_preparation_joined_leaves_it_interrupted() {
    for late in ["maintenance", "abandon"] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
        let ticket = harness.reserve().await;
        let lost = commands::hold_segment(&ticket, 2, true);
        let joined = commands::hold_join(&ticket);
        let mut execute = Some(spawn_execute(&harness, &ticket));
        bounded(lost.reached.notified()).await;
        lost.release(true);
        bounded(joined.reached.notified()).await;
        let maintenance = if late == "maintenance" {
            let app = harness.handle();
            Some(bounded(tokio::task::spawn_blocking(move || app.state::<PersistentStoreState>().acquire_raw_capture().unwrap())).await.unwrap())
        } else {
            abandon(execute.take().unwrap()).await;
            None
        };
        joined.release.notify_one();
        if let Some(execute) = execute { assert!(bounded(execute).await.unwrap().is_err(), "{late}"); }
        drop(maintenance);
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase.clone(), status.dispatch, status.preparation_ready), (Phase::Interrupted, RouteDispatch::None, false), "{late}");
        assert!(prefixed(&harness), "{late}");
        assert_eq!(server.requests(), 0, "{late}");
    }
}

// A stop the preparation heard while its promotion committed, whose driver then failed before its lifecycle observed
// the promotion, settles as that cancellation, and the record stays readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_heard_across_a_failed_promotion_settles_cancelled_and_stays_readable() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let gate = commands::hold_preparation(&ticket);
    let publication = commands::hold_publication(&ticket);
    let (promoted, fail) = service::fail_promotion_after_commit(&ticket);
    let execute = spawn_execute(&harness, &ticket);
    bounded(gate.reached.notified()).await;
    gate.release.notify_one();
    bounded(promoted).await.unwrap();
    abandon(execute).await;
    fail.send(()).unwrap();
    // The supervisor kept the heard stop for recovery, and nothing has read the record since.
    bounded(gate.failed.notified()).await;
    let app = harness.handle();
    let requested = ticket.clone();
    let mut read = tokio::spawn(async move { commands::status(app, requested, None).await });
    // This first read settles the record terminal and then waits for the supervisor's publication.
    tokio::select! {
        biased;
        result = &mut read => panic!("the read did not settle the record: {result:?}"),
        _ = bounded(publication.observed.notified()) => {}
    }
    gate.release_failure.notify_one();
    publication.release.notify_one();
    let read = bounded(read).await.unwrap();
    assert!(matches!(&read, Ok(status) if status.phase == Phase::Cancelled), "{read:?}");
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.cancel_decision, status.dispatch, status.preparation_ready),
        (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None, true));
    assert_eq!(server.requests(), 0);
}

// A lost acknowledgement of begin, the prefix or the promotion keeps the durable owner: the caller sees the error, the
// ticket is never offered to another execute, and recovery settles it once without a dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_preparation_acknowledgements_keep_the_owner_for_recovery() {
    for (segment, phase) in [(0, Phase::Interrupted), (2, Phase::Interrupted), (3, Phase::Cancelled)] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, prefix_trigger());
        let ticket = harness.reserve().await;
        let gate = commands::hold_segment(&ticket, segment, true);
        let execute = spawn_execute(&harness, &ticket);
        bounded(gate.reached.notified()).await;
        gate.release(true);
        assert!(bounded(execute).await.unwrap().is_err(), "{segment}");
        assert!(!commands::reserved(&ticket), "{segment}");
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase.clone(), status.dispatch, status.preparation_ready), (phase.clone(), RouteDispatch::None, segment == 3), "{segment}");
        assert_eq!(prefixed(&harness), segment != 0, "{segment}");
        let proof = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
        if segment != 0 { assert_effect_receipts(&proof); }
        assert_eq!(harness.execute(&ticket).await.phase, phase, "{segment}");
        assert_eq!(commands::proof(harness.handle(), ticket, None).await.unwrap().receipts, proof.receipts, "{segment}");
        assert_eq!(server.requests(), 0, "{segment}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_preparation_is_readable_only_after_its_publication() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup(&server.origin, json!({}), Some(json!([
        {"role":"user", "data":"<|endoftext|>", "chatId":"synthetic-special-token"}
    ])));
    let ticket = harness.reserve().await;
    let gate = commands::hold_publication(&ticket);
    let mut execute = spawn_execute(&harness, &ticket);
    bounded(gate.reached.notified()).await;
    assert_eq!(with_store(harness.state(), |store| store.generation_status(&ticket)).unwrap().phase, Phase::Failed);
    tokio::select! {
        biased;
        result = &mut execute => panic!("terminal preparation escaped before its publication: {result:?}"),
        _ = bounded(gate.observed.notified()) => {}
    }
    gate.release.notify_one();
    let status = bounded(execute).await.unwrap().unwrap();
    assert_eq!((status.phase, status.dispatch, status.failure.map(|failure| failure.category)), (Phase::Failed, RouteDispatch::None, Some("tokenizer".into())));
    assert_eq!(server.requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_memory_failure_survives_a_lost_prefix_acknowledgement_without_repeating_the_request() {
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let base = &fixture["base"];
    let message = "Synthetic summary provider failure.";
    for lost_ack in [false, true] {
        let server = serve("503 Service Unavailable", &json!({"error":message}).to_string(), false).await;
        let mut root = base["root"].clone();
        root["ollamaURL"] = json!(server.origin);
        let mut preset = base["preset"].clone();
        preset["maxContext"] = json!(280);
        let mut character = base["character"].clone();
        character["triggerscript"] = prefix_trigger()["triggerscript"].clone();
        let mut conversation = base["conversation"].clone();
        conversation["message"] = base["messages"].clone();
        character["chats"] = json!([conversation]);
        let harness = setup_database(root, preset, character);
        let ticket = harness.reserve().await;
        assert_eq!(server.requests(), 0);
        let status = if lost_ack {
            let cut = commands::hold_segment(&ticket, 2, true);
            let execute = spawn_execute(&harness, &ticket);
            bounded(cut.reached.notified()).await;
            cut.release(true);
            assert!(bounded(execute).await.unwrap().is_err());
            harness.settled(&ticket).await
        } else { harness.execute(&ticket).await };
        assert_eq!((status.phase, status.dispatch), (Phase::Failed, RouteDispatch::None));
        assert_eq!(status.preparation_error, Some(super::inputs::PreparationError::MemoryFailed));
        let failure = status.failure.unwrap();
        assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()), ("memory", Some(message)));
        assert_eq!(harness.conversation()["scriptstate"]["$ownedPrefix"], "kept");
        assert_eq!(harness.conversation()["lastMemory"], "prior-memory-marker");
        assert!(harness.conversation().get("supaMemoryData").is_none());
        let proof = commands::proof(harness.handle(), ticket.clone(), None).await.unwrap();
        assert_eq!(proof.at, "failed");
        bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
        commands::forget_host(&ticket);
        let reopened = harness.status(&ticket).await;
        assert_eq!(reopened.phase, Phase::Failed);
        let failure = reopened.failure.unwrap();
        assert_eq!((failure.category.as_str(), failure.sdk_message), ("memory", None));
        assert_eq!(harness.execute(&ticket).await.phase, Phase::Failed);
        assert_eq!(commands::proof(harness.handle(), ticket, None).await.unwrap().receipts, proof.receipts);
        assert_eq!(server.requests(), 1);
    }
}

// The preparing owner hands back a failure also for a record it settled Interrupted; the reply is the stored phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preparation_lost_with_its_worker_is_reported_interrupted_not_failed() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let segment = commands::hold_segment(&ticket, 1, false);
    let execute = spawn_execute(&harness, &ticket);
    bounded(segment.reached.notified()).await;
    let control = preparation_control(&harness, &ticket);
    let (_registration, entered, release) = gate_service_step(&control, 0, true);
    segment.release(false);
    bounded(entered).await.unwrap();
    // The worker's step loses its join, as a crashed worker would.
    drop(release);
    let status = bounded(execute).await.unwrap().unwrap();
    assert_eq!((status.phase.clone(), status.preparation_error.clone(), status.dispatch, status.diagnostics_available),
        (Phase::Interrupted, None, RouteDispatch::None, false));
    assert_eq!(status.failure.map(|failure| failure.category), Some("interrupted".into()));
    assert_eq!(server.requests(), 0);
}

// Abandonment during a start trigger's Lua call is a hard stop, which ends the wait for the call: the preparation settles
// as an abandoned preparation without a request while the call still runs on the Lua thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoning_execute_during_a_start_trigger_lua_call_stops_the_wait() {
    use crate::native_script::lua_thread::{test_hold, TEST_HOLD};
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let code = format!("function onStart(id)\n  {TEST_HOLD}('abandon')\nend\n");
    let character = json!({"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]});
    let harness = setup_character(&server.origin, json!({}), None, character);
    let ticket = harness.reserve().await;
    let (entered, running) = tokio::sync::oneshot::channel();
    // Dropping `release` ends the hold, on every path out of this test.
    let (release, hold) = std::sync::mpsc::channel::<()>();
    test_hold("abandon", entered, hold);
    let execute = spawn_execute(&harness, &ticket);
    bounded(running).await.unwrap();
    let control = preparation_control(&harness, &ticket);
    abandon(execute).await;
    assert!(control.is_cancelled());
    // The hold lasts until `release` drops, after this wait.
    let status = tokio::time::timeout(Duration::from_secs(10), harness.settled(&ticket)).await
        .expect("the preparation waited for its Lua call after a hard stop");
    assert_eq!((status.phase.clone(), status.cancel_decision, status.dispatch, status.preparation_ready),
        (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None, false));
    let proof = commands::proof(harness.handle(), ticket, None).await.unwrap();
    assert_eq!((proof.at, proof.affected_unit_keys.clone()), ("cancelled", interaction_keys()));
    assert_effect_receipts(&proof);
    assert_eq!(server.requests(), 0);
    drop(release);
}
