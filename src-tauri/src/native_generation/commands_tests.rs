use super::{
    commands::{self, Reservation, RouteDispatch, RouteOutput, RouteStatus},
    ollama_decode::Cancellation,
    operation::{Phase, Ticket},
    owner,
    preparation_owner::tests::{gate_service_step, GateRegistration},
    service,
};
use crate::persistent_store::{
    commands::{with_store, with_store_mut},
    generation::{preparation_tests::with_sub_model, CancelReason},
    PersistentStore, PersistentStoreState, StoreResult,
};
use loopback::serve;
use risunest_sync_wire::unit::UnitKey;
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::Duration};
use tauri::{test::MockRuntime, AppHandle, Manager};

const USER_AGENT: &str = "Mozilla/5.0 (Synthetic) RisuNest-command-test";

#[path = "lua_request_tests.rs"]
mod lua_request;

#[path = "trigger_similarity_tests.rs"]
mod trigger_similarity;
#[path = "emotion_tests.rs"]
mod emotion;

#[path = "plugin_provider_tests.rs"]
mod plugin_provider;
#[path = "live_display_tests.rs"]
mod live_display;

mod loopback {
    use std::{sync::{Arc, Mutex}, time::Duration};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}, sync::watch, task::JoinHandle};

    enum Release { Hold, All, Except(usize), Through(usize) }

    struct Shared {
        status: &'static str,
        body: String,
        partial: Option<String>,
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
        serve_split(status, body, hold, summary, None).await
    }

    pub async fn serve_split(status: &'static str, body: &str, hold: bool, summary: Option<(Vec<u8>, String)>, partial: Option<String>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let shared = Arc::new(Shared { status, body: body.to_owned(), partial, summary, requests: watch::channel(0).0, dropped: watch::channel(0).0,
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
        let reply = summary_reply.unwrap_or(&shared.body);
        let partial = shared.partial.as_deref().filter(|_| summary_reply.is_none());
        let content_type = if partial.is_some() { "application/x-ndjson" }
            else if reply.starts_with("data: ") { "text/event-stream" } else { "application/json" };
        let head = format!("HTTP/1.1 {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            shared.status, partial.map_or(0, str::len) + reply.len());
        if let Some(first) = partial {
            if stream.write_all(head.as_bytes()).await.is_err() || stream.write_all(first.as_bytes()).await.is_err() { return; }
        }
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
        if partial.is_none() && stream.write_all(head.as_bytes()).await.is_err() { return; }
        if stream.write_all(reply.as_bytes()).await.is_ok() { let _ = stream.shutdown().await; }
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
    assert_eq!(json!(stale), json!({"stale":true}));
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
        "messages":[{"role":"user","content":"Suggest a reply."}], "host":host, "pageServes":true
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

#[tokio::test]
async fn an_auxiliary_request_that_the_page_does_not_serve_ends_without_it() {
    let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let server = serve("200 OK", &json!({"candidates":[{"content":{"role":"model","parts":[
        {"text":"Low tide."},{"inlineData":{"mimeType":"image/png","data":image}}]}}]}).to_string(), false).await;
    let harness = setup(&server.origin, json!({"subModel":"xcustom:::drawing","requestRetrys":0,"customModels":[{"id":"xcustom:::drawing",
        "internalId":"drawing","format":5,"url":format!("{}/drawing", server.origin),"key":"synthetic-key","flags":[1]}]}), None);
    // The base model is one of a plugin, which this request does not ask.
    let mut host = page_host(false);
    host["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":0,
        "bodyIntercepters":0,"chatOutput":0,"provider":{"name":"base","registered":true,"model":{"id":"pluginmodel:::base","flags":[]}}});
    let call = |model: &str| {
        let request = serde_json::from_value(json!({
            "requestId":uuid::Uuid::new_v4().to_string(), "expectedRevision":harness.revision(), "mode":"submodel",
            "options":{"direct":true,"staticModel":model,"genTime":1}, "characterId":"character", "conversationId":"conversation",
            "effectivePresetId":"preset-a", "messages":[{"role":"user","content":"Paint."}], "host":host.clone()
        })).unwrap();
        bounded(commands::auxiliary(harness.handle(), request))
    };
    let answer = json!(call("xcustom:::drawing").await.unwrap());
    let [drawn] = answer["images"].as_array().map_or(&[][..], Vec::as_slice) else { panic!("no image: {answer}") };
    assert_eq!(drawn["data"], image);
    assert_eq!(answer["result"], format!("Low tide.\n\n{{{{inlayeddata::{}}}}}", drawn["key"].as_str().unwrap()));
    // A model that only the page can ask is refused at once.
    let refused = call("pluginmodel:::base").await.unwrap();
    assert_eq!(json!(refused), json!({"type":"fail","thrown":true,"result":"Plugin sandbox terminated"}));
    assert_eq!(server.requests(), 1);
}

#[tokio::test]
async fn auxiliary_retries_end_with_the_page_that_asked() {
    // A reply in an excluded script is asked for again. The second attempt gets no reply.
    let server = serve("200 OK", &reply(json!("Latin")), true).await;
    server.release_through(1);
    let harness = setup(&server.origin, json!({"subModel":"ollama-hosted","requestRetrys":1,"banCharacterset":["Latin"]}), None);
    let request = serde_json::from_value(json!({
        "requestId":uuid::Uuid::new_v4().to_string(), "expectedRevision":harness.revision(), "mode":"submodel",
        "options":{"banCharacterset":["Latin"]},
        "characterId":"character", "conversationId":"conversation", "effectivePresetId":"preset-a",
        "messages":[{"role":"user","content":"Suggest a reply."}], "host":page_host(false)
    })).unwrap();
    let (answer, ()) = bounded(async {
        tokio::join!(commands::auxiliary(harness.handle(), request), async {
            server.requested(2).await;
            harness.state().reset_renderer_session().unwrap();
        })
    }).await;
    assert_eq!(json!(answer.unwrap()), json!({"type":"fail","result":"Aborted"}));
    server.closed_by_client(1).await;
    assert_eq!(server.requests(), 2);
}

#[tokio::test]
async fn auxiliary_replies_are_held_against_the_live_excluded_scripts() {
    let server = serve("200 OK", &reply(json!("Latin")), true).await;
    let harness = setup(&server.origin, json!({"subModel":"ollama-hosted","requestRetrys":1}), None);
    let id = uuid::Uuid::new_v4().to_string();
    let request = serde_json::from_value(json!({
        "requestId":id, "expectedRevision":harness.revision(), "mode":"submodel", "options":{},
        "characterId":"character", "conversationId":"conversation", "effectivePresetId":"preset-a",
        "messages":[{"role":"user","content":"Suggest a reply."}], "host":page_host(false)
    })).unwrap();
    let exclude = |scripts: &[&str]| commands::native_generation_aux_bans(id.clone(), scripts.iter().map(|&name| name.into()).collect());
    assert!(!exclude(&["Latin"]).await.unwrap(), "the request has not started");
    let (answer, ()) = bounded(async {
        tokio::join!(commands::auxiliary(harness.handle(), request), async {
            // The first reply is in a script excluded after its request, and the second one is allowed again.
            server.requested(1).await;
            assert!(exclude(&["Latin"]).await.unwrap());
            server.release_through(1);
            server.requested(2).await;
            assert!(exclude(&["NotAScript"]).await.is_err());
            assert!(exclude(&["Hangul"]).await.unwrap());
            server.release_through(2);
        })
    }).await;
    assert_eq!(json!(answer.unwrap()), json!({"type":"success","result":"Latin","model":"ollama-hosted"}));
    assert_eq!(server.requests(), 2);
    assert!(!exclude(&[]).await.unwrap(), "the request has ended");
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-text.json")).unwrap()
}

// Fields drop in order: the app and its store close before the directory is removed.
struct Harness { app: crate::test_app::MockApp, _directory: tempfile::TempDir }

fn setup(origin: &str, root: Value, messages: Option<Value>) -> Harness { setup_character(origin, root, messages, json!({})) }

// `character` replaces the fixture character's fields it names.
fn setup_character(origin: &str, root: Value, messages: Option<Value>, character_fields: Value) -> Harness {
    setup_character_with_preset(origin, root, json!({}), messages, character_fields)
}

fn setup_character_with_preset(origin: &str, root: Value, preset_fields: Value, messages: Option<Value>, character_fields: Value) -> Harness {
    let fixture = fixture();
    let mut database = fixture["root"].clone();
    database["ollamaURL"] = json!(origin);
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = messages.unwrap_or_else(|| fixture["messages"].clone());
    let mut character = fixture["character"].clone();
    for (key, value) in character_fields.as_object().unwrap() { character[key] = value.clone(); }
    character["chats"] = json!([conversation]);
    let mut preset = with_sub_model(&root, fixture["preset"].clone());
    for (key, value) in preset_fields.as_object().unwrap() { preset[key] = value.clone(); }
    setup_database(database, preset, character)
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
        r#"["conversation","character","conversation","authorNotePreset"]"#.into(),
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
            {"settings":{"useExperimentalImpl":true,"queryChatCount":4,"preserveOrphanedMemory":true,"similarMemoryRatio":0}}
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
async fn windowed_hypa_v3_reserves_the_page_only_for_the_searches_it_runs() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    for (model, settings, local) in [
        ("MiniLM", json!({"useExperimentalImpl":true,"similarMemoryRatio":0.0,"summarizationMaxConcurrent":2}), false),
        ("MiniLM", json!({"similarMemoryRatio":0.4}), true),
        ("voyageContext4", json!({"similarMemoryRatio":0.4}), false),
        ("voyageContext4", json!({"useExperimentalImpl":true,"similarMemoryRatio":0.4}), false),
    ] {
        let harness = setup_character(&server.origin, json!({"hypaV3":true,"hypaV3Settings":settings,"hypaModel":model}),
            None, json!({"supaMemory":true}));
        let before = harness.messages();
        let mut request = harness.reserve_request();
        request["historyWindow"] = json!({"multiplier": 1.0});
        let reserved = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { local_embedding, finish_local_embedding_on_stop: false, .. } = reserved else { panic!("{model}: {reserved:?}") };
        assert_eq!(local_embedding, local, "{model} {settings}");
        assert_eq!(harness.messages(), before);
        assert_eq!(server.requests(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_hypa_v3_summary_sends_only_the_tail_beyond_the_complete_history_limit() {
    let corpus: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.expected.json")).unwrap();
    let id = "hypav3-summary-success";
    let base = &corpus["base"];
    let entry = corpus["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap();
    let result = &capture["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap()["result"];
    let main = result["trace"].as_array().unwrap().iter().find(|step| step["phase"] == "main").unwrap();
    let output = &result["output"];
    let server = serve("200 OK", &reply(output["data"].clone()), false).await;
    let mut root = base["root"].clone();
    root.as_object_mut().unwrap().extend(entry["root"].as_object().unwrap().clone());
    root["ollamaURL"] = json!(server.origin);
    let mut preset = base["preset"].clone();
    preset.as_object_mut().unwrap().extend(entry["preset"].as_object().unwrap().clone());

    // Extend the prefix covered by the TS summary. The saved greeting memo is null.
    // The primary request and its token counts must stay identical.
    let mut messages = (0..200).map(|index| json!({"role":"user","data":"Earlier turn.","chatId":format!("old-{index}")}))
        .collect::<Vec<_>>();
    messages.extend_from_slice(base["messages"].as_array().unwrap());
    let mut conversation = base["conversation"].clone();
    conversation["message"] = json!(messages);
    let mut summaries = result["afterReloadStored"]["hypaV3Data"]["value"]["summaries"].clone();
    summaries[0]["chatMemos"].as_array_mut().unwrap().insert(0, Value::Null);
    conversation["hypaV3Data"] = json!({"summaries":summaries});
    let mut character = base["character"].clone();
    character["firstMessage"] = json!("Greeting before the stored summary.");
    character["chats"] = json!([conversation]);
    let mut host = page_host(false);
    host["summaryAwareTotal"] = json!(messages.len());
    let window_start = |harness: &Harness, ticket: &Ticket| {
        let journal = with_store(harness.state(), |store| Ok(generation_journal(store))).unwrap();
        journal["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["window"]["start"].as_u64()
    };
    // Experimental memory requires an explicit window to omit the summarized prefix.
    let mut experimental = root.clone();
    experimental["hypaV3Presets"][0]["settings"]["useExperimentalImpl"] = json!(true);
    let full = setup_database(experimental, preset.clone(), character.clone());
    let Reservation::Ticket { ticket, .. } = full.reservation_with_host(host.clone()).await else { panic!("not reserved") };
    assert_eq!(window_start(&full, &ticket), None);

    let harness = setup_database(root, preset, character);
    let revision = harness.revision();
    let ticket = match harness.reservation_with_host(host).await {
        Reservation::Ticket { ticket, .. } => ticket,
        other => panic!("saved summary not reserved: {other:?}"),
    };
    assert!(window_start(&harness, &ticket).is_some_and(|start| start >= 200));
    assert_eq!(harness.revision(), revision);
    assert_eq!(server.requests(), 0);

    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.dispatch, status.output), (Phase::Completed, RouteDispatch::Issued, RouteOutput::Committed));
    assert_eq!(server.requests(), 1, "no new summary or repeated primary request");
    assert_eq!(server.bodies()[0], main["body"].as_str().unwrap().as_bytes());
    let proof = commands::proof(harness.handle(), ticket).await.unwrap();
    let mut affected = effect_keys();
    affected.push(r#"["conversation","character","conversation","hypaV3Data"]"#.into());
    affected.push(messages_key());
    assert_eq!(proof.affected_unit_keys, affected);
    assert_effect_receipts(&proof);

    let reopened = PersistentStore::open(harness._directory.path()).unwrap();
    let saved = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let mut memory = result["afterReloadStored"]["hypaV3Data"]["value"].clone();
    memory["summaries"] = summaries;
    assert_eq!(saved["hypaV3Data"], memory);
    for field in ["supaMemoryData", "hypaV2Data", "lastMemory"] {
        assert_eq!(saved.get(field), result["afterReloadStored"][field].get("value"), "{field}");
    }
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(rows.len(), messages.len() + 1);
    assert!(rows[..messages.len()] == messages, "original messages and IDs must survive unchanged");
    let row = rows.last().unwrap();
    assert_eq!(row["chatId"], status.message_id);
    assert_eq!((&row["role"], &row["data"]), (&output["role"], &output["data"]));
    for field in ["inputTokens", "outputTokens"] {
        assert_eq!(row["generationInfo"][field], output[field], "{field}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hypa_v3_replays_cold_and_warm_and_settles_a_held_query() {
    for model in ["MiniLM", "nomicGPU"] {
        compare_local_embedding("hypav3-remote-similarity-picks-middle", false, Some(model), false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hanurai_replays_cold_and_warm_and_finishes_inference_after_stop() {
    for streaming in [false, true] {
        compare_local_embedding("hanurai-remote-embedding", false, None, streaming).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hypa_v2_replays_cold_and_warm_and_finishes_inference_after_stop() {
    for streaming in [false, true] {
        compare_local_embedding("hypav2-remote-embedding", false, None, streaming).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_hypa_v2_without_documents_still_queries_recent_chats() {
    compare_local_embedding("hypav2-remote-embedding", true, None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_legacy_hypa_retrieves_before_summary() {
    for (selected, streaming) in [(None, false), (Some("bgeM3KoGPU"), false), (Some("bgeM3KoGPU"), true)] {
        compare_local_embedding("legacy-hypa-ranked-stored-resume", false, selected, streaming).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_minilm_legacy_hypa_ranks_stored_chunks_with_blocked_and_registered_plugin_fallbacks() {
    compare_local_embedding_with_fallback("legacy-hypa-ranked-stored-resume", false, None, false, Some("fixture")).await;
}

async fn compare_local_embedding(case_id: &str, no_documents: bool, selected: Option<&str>, streaming: bool) {
    compare_local_embedding_with_fallback(case_id, no_documents, selected, streaming, None).await;
}

fn memory_reference(case_id: &str) -> (Value, Value, Value) {
    let corpus: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.expected.json")).unwrap();
    let entry = corpus["cases"].as_array().unwrap().iter().find(|case| case["id"] == case_id).unwrap();
    let result = &capture["cases"].as_array().unwrap().iter().find(|case| case["id"] == case_id).unwrap()["result"];
    (corpus["base"].clone(), entry.clone(), result.clone())
}

fn minilm_answer(step: &Value) -> Value {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let vectors = step["vectors"].as_array().unwrap();
    let dimensions = vectors[0].as_array().unwrap().len();
    let bytes = vectors.iter().flat_map(|row| row.as_array().unwrap())
        .flat_map(|component| (component.as_f64().unwrap() as f32).to_le_bytes()).collect::<Vec<_>>();
    json!({"ok":true,"value":{"dimensions":dimensions,"data":STANDARD.encode(bytes)}})
}

#[derive(Debug, PartialEq)]
enum SummaryRun { Success, Failure, Stop, StopContinue, Lost, Silent, SilentLost, Rejected }

/// Lets every timer of the last ten minutes run out while the page is quiet. It needs the current-thread runtime.
async fn silent_page() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(600)).await;
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(50)).await;
}

// The page computes a summary on its own thread, so it cannot poll until the summary is done.
#[tokio::test]
async fn a_send_waits_for_a_summary_that_keeps_the_page_silent_until_the_page_is_replaced() {
    for case_id in ["supa-summary-success", "hypav2-remote-embedding"] {
        for run in [SummaryRun::Silent, SummaryRun::SilentLost] { compare_local_summary(case_id, run).await; }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_distilbart_matches_supa_send_and_preserves_owned_stops() {
    for run in [SummaryRun::Success, SummaryRun::Failure, SummaryRun::Lost, SummaryRun::Rejected] {
        compare_local_summary("supa-summary-success", run).await;
    }
    compare_local_summary("supa-abort-during-summary", SummaryRun::Stop).await;
    compare_local_summary("decline-local-summary-distilbart", SummaryRun::Success).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_distilbart_and_minilm_share_hypav2_preparation() {
    for run in [SummaryRun::Success, SummaryRun::Failure, SummaryRun::Stop, SummaryRun::StopContinue, SummaryRun::Lost] {
        compare_local_summary("hypav2-remote-embedding", run).await;
    }
}

// The TS oracle runs these histories with local inference and the same synthetic results as the HTTP captures.
async fn compare_local_summary(case_id: &str, run: SummaryRun) {
    use super::host_port::HostExchange;
    let (base, entry, result) = memory_reference(case_id);
    let v2 = entry["mode"] == "hypav2";
    let trace = result["trace"].as_array().unwrap();
    let output = &result["output"]["data"];
    let server = serve(if run == SummaryRun::Rejected { "400 Bad Request" } else { "200 OK" }, &reply(output.clone()), false).await;
    let mut root = base["root"].clone();
    if let Some(fields) = entry["root"].as_object() { root.as_object_mut().unwrap().extend(fields.clone()); }
    root["ollamaURL"] = json!(server.origin);
    root["supaModelType"] = json!("distilbart");
    root.as_object_mut().unwrap().remove("supaMemoryKey");
    if v2 { root["hypaModel"] = json!("MiniLM"); }
    let mut preset = base["preset"].clone();
    if let Some(fields) = entry["preset"].as_object() { preset.as_object_mut().unwrap().extend(fields.clone()); }
    let mut character = base["character"].clone();
    character["chats"] = json!([base["conversation"]]);
    character["chats"][0]["message"] = base["messages"].clone();
    let harness = setup_database(root, preset, character);
    let before = harness.conversation();
    let mut request = harness.reserve_request();
    if run == SummaryRun::StopContinue {
        request["intent"] = json!({"kind":"continue","usedContinueTokens":0});
    }
    request["host"] = json!({
        "timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},
        "regexExcluded":false,"localDistilBart":true,"localMiniLM":v2
    });
    let reserved = harness.reserve_request_value(request).await.unwrap();
    let stop = matches!(run, SummaryRun::Stop | SummaryRun::StopContinue);
    let Reservation::Ticket { ticket, local_summary: true, local_embedding, .. } = reserved
        else { panic!("{case_id} {run:?}: expected a summary host: {reserved:?}") };
    assert_eq!(local_embedding, v2);
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
        consumer.clone(), true, holding, answer, wait);
    let started = std::time::Instant::now();
    let execution = spawn_execute(&harness, &ticket);
    let mut calls = Vec::new();
    if trace[0]["phase"] == "summary" {
        let summary: Value = serde_json::from_str(trace[0]["body"].as_str().unwrap()).unwrap();
        let call = |text: &Value| json!({"kind":"localSummary","text":text,"finishOnStop":true});
        let batch = call(&summary["messages"][0]["content"]);
        if run == SummaryRun::Failure {
            let error = json!({"ok":false,"message":"Error: Synthetic DistilBART failure."});
            calls.push((batch, error.clone()));
            if v2 {
                // HypaV2 skips the failed batch and tries the next pair before protecting the final four messages.
                let messages = &before["message"];
                let next = format!("user: {}\nassistant: {}", messages[2]["data"].as_str().unwrap(), messages[3]["data"].as_str().unwrap());
                calls.push((call(&json!(next)), error));
            }
        } else {
            calls.push((batch, json!({"ok":true,"value":entry["steps"][0]["content"]})));
            for (index, step) in trace.iter().enumerate().filter(|(_, step)| step["phase"] == "embedding") {
                let request: Value = serde_json::from_str(step["body"].as_str().unwrap()).unwrap();
                let input = &request["input"];
                let texts = if input.is_array() { input.clone() } else { json!([input]) };
                calls.push((json!({"kind":"embed","model":"MiniLM","texts":texts,"finishOnStop":true}), minilm_answer(&entry["steps"][index])));
            }
        }
    }
    let (mut before_memory, mut held) = (None, Duration::ZERO);
    for (expected, answer) in calls {
        let offered = exchange(None, None, Some(25_000)).await.unwrap();
        let offered_at = std::time::Instant::now();
        before_memory.get_or_insert(offered_at - started);
        let HostExchange::Call { id, .. } = offered else { panic!("{case_id} {run:?}: expected inference, got {offered:?}") };
        assert_eq!(serde_json::to_value(&offered).unwrap()["call"], expected, "{case_id} {run:?}");
        assert_eq!(server.requests(), 0);
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
        if matches!(run, SummaryRun::Silent | SummaryRun::SilentLost) { silent_page().await; }
        if run == SummaryRun::SilentLost {
            harness.state().reset_renderer_session().unwrap();
            assert_eq!(bounded(harness.settled(&ticket)).await.cancel_decision, Some(CancelReason::Authority));
            break;
        }
        if run == SummaryRun::Lost {
            harness.state().reset_renderer_session().unwrap();
            assert!(matches!(exchange(Some(id), Some(part), None).await.unwrap(), HostExchange::Closed));
            break;
        }
        if stop && expected["kind"] == "localSummary" {
            let status = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!(status.phase, Phase::Running);
        }
        if run == SummaryRun::Rejected {
            tokio::time::sleep(Duration::from_millis(50)).await;
            held += offered_at.elapsed();
        }
        exchange(Some(id), Some(part), None).await.unwrap();
    }
    assert!(matches!(exchange(None, None, Some(25_000)).await.unwrap(), HostExchange::Closed), "{case_id} {run:?}");
    bounded(execution).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    let reopened = PersistentStore::open(harness._directory.path()).unwrap();
    let saved = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    if matches!(run, SummaryRun::Success | SummaryRun::Silent) {
        assert_eq!((status.phase, status.dispatch, status.output), (Phase::Completed, RouteDispatch::Issued, RouteOutput::Committed));
        assert_eq!(server.bodies(), [trace.last().unwrap()["body"].as_str().unwrap().as_bytes().to_vec()]);
        for field in ["supaMemoryData", "hypaV2Data", "lastMemory"] {
            assert_eq!(saved.get(field), result["afterReloadStored"][field].get("value"), "{case_id}: {field}");
        }
        assert_eq!(saved["message"].as_array().unwrap().last().unwrap()["data"], *output);
        return;
    }
    if run == SummaryRun::Rejected {
        assert_eq!((status.phase, status.dispatch, status.output), (Phase::Failed, RouteDispatch::Issued, RouteOutput::None));
        let (info, before) = (status.error_info.unwrap(), before_memory.unwrap());
        // The page held the memory, not the preparation around it. Each clock can round one millisecond up.
        assert!(info.stage1 <= before.as_millis() as u64 + 1, "{info:?} {before:?}");
        assert!(info.stage2.unwrap() >= held.as_millis() as u64, "{info:?} {held:?}");
        return;
    }
    assert_eq!((status.dispatch, status.output), (RouteDispatch::None, RouteOutput::None));
    assert_eq!(server.requests(), 0);
    let mut expected = before;
    if run == SummaryRun::Failure {
        assert_eq!(status.phase, Phase::Failed);
        let failure = status.failure.unwrap();
        assert_eq!(failure.category, "memory");
        let message = failure.sdk_message.unwrap();
        if v2 { assert!(message.contains("can't summarize last 4 messages"), "{message}"); }
        else { assert_eq!(message, "SupaMemory: Summarizer: Error: Synthetic DistilBART failure."); }
    } else {
        assert_eq!(status.phase, Phase::Cancelled);
        if stop {
            assert_eq!(status.cancel_decision, Some(CancelReason::User));
            for field in ["supaMemoryData", "hypaV2Data", "lastMemory"] {
                if let Some(value) = result["afterReloadStored"][field].get("value") { expected[field] = value.clone(); }
            }
        }
    }
    assert_eq!(saved, expected, "{case_id} {run:?}");
}

async fn compare_local_embedding_with_fallback(case_id: &str, no_documents: bool, selected: Option<&str>, streaming: bool,
    plugin_fallback: Option<&str>) {
    use super::host_port::HostExchange;

    // Replay captured embedding vectors via the WebView. Only the primary request changes for streaming.
    let (base, entry, result) = memory_reference(case_id);
    let hypa_v2 = entry["mode"] == "hypav2";
    let legacy = entry["mode"] == "supa" && entry["root"]["hypaMemory"] == true;
    let drains_on_stop = hypa_v2 || entry["mode"] == "hanurai" || legacy;
    let steps = entry["steps"].as_array().unwrap();
    let doc_position = steps.iter().position(|step| step["phase"] == "embedding").unwrap();
    let embedding_end = steps.iter().rposition(|step| step["phase"] == "embedding").unwrap() + 1;
    let documents = steps[doc_position]["vectors"].as_array().unwrap();
    let dimensions = documents[0].as_array().unwrap().len();
    let cache = if no_documents { (0, 0) }
        else { (result["embeddingCache"].as_array().unwrap().len() as u64, (documents.len() * dimensions * 4) as u64) };
    let trace = result["trace"].as_array().unwrap();
    let main = trace.last().unwrap()["body"].as_str().unwrap();
    let output = &result["output"]["data"];
    let summary_position = steps.iter().position(|step| step["phase"] == "summary").filter(|_| !no_documents);
    let summary = summary_position.map(|i| {
        (trace[i]["body"].as_str().unwrap().as_bytes().to_vec(), reply(steps[i]["content"].clone()))
    });
    let mut primary = reply(output.clone());
    let mut main = main.to_owned();
    if streaming {
        main = format!(r#"{},"stream":true}}"#, main.strip_suffix(r#","stream":false}"#).unwrap());
        primary = format!("{}\n{}\n", json!({"message":{"role":"assistant","content":output},"done":false}), reply(json!("")));
    }
    let server = loopback::serve_replies("200 OK", &primary, true, summary).await;
    let mut root = base["root"].as_object().unwrap().clone();
    root.extend(entry["root"].as_object().unwrap().clone());
    root.remove("hypaCustomSettings");
    root.insert("useStreaming".into(), json!(streaming));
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
    if entry["mode"] == "hypav3" && model == "MiniLM" { attempts.push(("stopped-continue", Phase::Cancelled)); }
    if drains_on_stop { attempts.extend([("stopped-documents", Phase::Cancelled), ("stopped-error", Phase::Cancelled)]); }
    if !drains_on_stop || legacy { attempts.push(("failed", Phase::Failed)); }
    if streaming && hypa_v2 { attempts.push(("stop-issued", Phase::Cancelled)); }
    attempts.push(("lost", Phase::Failed));
    if no_documents || plugin_fallback.is_some() { attempts.truncate(1); }
    if plugin_fallback.is_some() { attempts.push(("plugin-continue", Phase::Completed)); }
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
    if let Some(name) = plugin_fallback {
        preset.get_mut("fallbackModels").unwrap()["model"] = json!(["", format!("pluginmodel:::{name}")]);
    }
    let mut harness = setup_database(Value::Object(root), Value::Object(preset), character);

    let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},
        "regexExcluded":false,"localMiniLM":true});
    for (index, (conversation_id, phase)) in attempts.into_iter().enumerate() {
        let stop_on_documents = conversation_id == "stopped-documents";
        let stop_then_error = conversation_id == "stopped-error";
        let renderer_lost = conversation_id == "lost";
        let stop_issued = conversation_id == "stop-issued";
        let drains = drains_on_stop && phase == Phase::Cancelled && !stop_issued;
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
        if conversation_id == "stopped-continue" {
            request["intent"] = json!({"kind":"continue","usedContinueTokens":0});
            request["historyWindow"] = json!({"multiplier":1.0});
        }
        if let Some(name) = plugin_fallback {
            if conversation_id == "plugin-continue" {
                request["intent"] = json!({"kind":"continue","usedContinueTokens":0});
                request["host"]["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":0,
                    "replacerBeforeRequest":0,"replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0,
                    "fallbackProviders":[{"name":name,"registered":true,"model":{"id":format!("pluginmodel:::{name}"),"flags":[6]}}]});
            } else {
                request["host"]["blockPlugins"] = json!(true);
            }
        }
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

        if stop_issued { server.release_except(requests_before + usize::from(summary_position.is_some())); }
        let execution = spawn_execute(&harness, &ticket);
        let first_query = doc_position + 1;
        let first = doc_position + usize::from(!cold || no_documents);
        let dispatch = phase == Phase::Completed || stop_issued;
        let completes_search = dispatch || (drains && !stop_then_error);
        let last = if completes_search { embedding_end } else { first_query + 1 };
        let sent_summary = summary_position.filter(|&i| i < doc_position || completes_search);
        let summary_count = usize::from(sent_summary.is_some());
        for position in first..last {
            let expected_input: Value = serde_json::from_str(trace[position]["body"].as_str().unwrap()).unwrap();
            let texts = if position == doc_position { expected_input["input"].clone() } else { json!([expected_input["input"]]) };
            let offered = exchange(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = offered else { panic!("expected a {model} call: {offered:?}") };
            let mut wire = json!({"kind":"embed","model":model,"texts":texts});
            if drains_on_stop { wire["finishOnStop"] = json!(true); }
            assert_eq!(serde_json::to_value(&offered).unwrap()["call"], wire, "memory embedding model and inputs");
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
            } else { minilm_answer(&steps[position]) };
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
            if (phase == Phase::Cancelled && !drains_on_stop) || renderer_lost {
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
            assert_eq!(issued.streaming, streaming);
            server.release();
        } else if stop_issued {
            server.requested(requests_before + summary_count + 1).await;
            assert!(harness.issued(&ticket).await.streaming);
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            server.closed_by_client(1).await;
        }
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, phase, "{conversation_id}");
        assert_eq!(server.requests(), requests_before + summary_count + usize::from(dispatch));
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
            let prior = before["message"].as_array().unwrap();
            if conversation_id == "plugin-continue" {
                assert_eq!(&messages[..messages.len()-1], &prior[..prior.len()-1]);
                let prefix = prior.last().unwrap()["data"].as_str().unwrap();
                assert_eq!(messages.last().unwrap()["data"], format!("{prefix}{}", output.as_str().unwrap()));
            } else {
                assert_eq!(&messages[..messages.len()-1], prior);
                assert_eq!(messages.last().unwrap()["data"], *output);
            }
        } else {
            let dispatch = if stop_issued { RouteDispatch::Issued } else { RouteDispatch::None };
            assert_eq!((status.dispatch, status.output), (dispatch, RouteOutput::None));
            if stop_issued {
                assert_eq!(status.cancel_decision, Some(CancelReason::User));
                assert_eq!(bodies.last().unwrap(), main.as_bytes());
            }
            let mut expected = before;
            // The summary precedes the search and outlives its failure.
            if hypa_v2 && sent_summary.is_some() {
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

    let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.output_message_id.clone()), ("completed", affected_keys(), Some(status.message_id.clone())));
    assert!(proof.receipts.output.is_some() && proof.receipts.normalization.is_none());
    assert_effect_receipts(&proof);
    assert!(!proof.failed_with_output);
    assert_eq!(proof.revision, harness.revision());
    let value = serde_json::to_value(&proof).unwrap();
    assert_eq!(keys(&value), BTreeSet::from(["ticket", "revision", "at", "affectedUnitKeys", "outputMessageId", "receipts", "failedWithOutput"]));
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

    server.requested(1).await;
    server.release_through(1);
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "the acknowledged clear was lost at promotion: {:?}", status.failure);
    let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    assert_eq!(request["stream"], false);
    assert_eq!(harness.messages().last().unwrap()["data"], "안녕");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charset_edits_during_a_send_apply_to_its_next_reply() {
    use super::host_port::HostExchange;
    for outcome in ["kept", "cleared", "stopped", "unread"] {
        let server = serve("200 OK", &reply(json!("안녕")), true).await;
        let harness = setup(&server.origin, json!({"useStreaming":false,"requestRetrys":1}), None);
        let before = harness.messages();
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        server.requested(1).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let update = |bans: Vec<String>| commands::update_preparation_bans(harness.handle(), ticket.clone(), consumer.clone(), bans);
        assert!(matches!(update(vec!["Thai".into(), "Hang".into()]).await.unwrap(), HostExchange::Idle), "the request is already sent");
        server.release_through(1);
        server.requested(2).await;
        assert_eq!(server.bodies()[1], server.bodies()[0]);
        match outcome {
            "cleared" => { update(vec![]).await.unwrap(); }
            "stopped" => {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
                server.closed_by_client(1).await;
            }
            // A page that can publish no further edit leaves its last list in force.
            "unread" => {
                let released = commands::release_ban_updates(harness.handle(), ticket.clone(), consumer.clone()).await.unwrap();
                assert!(matches!(released, HostExchange::Closed));
                assert!(matches!(update(vec![]).await.unwrap(), HostExchange::Closed));
            }
            _ => {}
        }
        server.release();
        let status = harness.settled(&ticket).await;
        assert_eq!(server.requests(), 2, "{outcome}: a rejected reply counts under requestRetrys");
        match outcome {
            "cleared" => {
                assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
                assert_eq!(harness.messages().last().unwrap()["data"], "안녕");
                continue;
            }
            "stopped" => assert_eq!((status.phase, status.cancel_decision), (Phase::Cancelled, Some(CancelReason::User))),
            _ => {
                assert_eq!((status.phase, status.dispatch), (Phase::Failed, RouteDispatch::Issued), "{outcome}");
                let failure = status.failure.unwrap();
                assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.sdk_message), ("banned", Some("Hang"), None), "{outcome}");
                assert!(status.error_info.unwrap().returned_failure, "{outcome}: the page writes no error row");
            }
        }
        assert_eq!(harness.messages(), before, "{outcome}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charset_reservation_exposes_its_initial_list() {
    let server = serve("200 OK", &reply(json!("Unused.")), false).await;
    for bans in [Some(json!(["Hang", "Latin"])), None] {
        let harness = setup(&server.origin, json!({"banCharacterset":bans.clone().unwrap_or(json!([]))}), None);
        let value = serde_json::to_value(harness.reservation().await).unwrap();
        assert!(value.get("ticket").is_some(), "{value}");
        assert_eq!(value.get("banCharacterset"), bans.as_ref(), "{value}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reservation_without_the_page_it_needs_is_rejected_by_name() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    // The image inside the chat needs a page that takes calls.
    let harness = setup_character(&server.origin, json!({}), None, json!({"viewScreen":"imggen","inlayViewScreen":true}));
    let revision = harness.revision();
    let mut request = harness.reserve_request();
    request["host"] = page_host(false);
    assert_rejected(harness.reserve_request_value(request).await, "inlayViewScreen");
    assert_eq!(harness.revision(), revision);
    assert!(with_store(harness.state(), |store| store.generation_active()).unwrap().is_empty());
    assert_eq!(server.requests(), 0);
}

#[tokio::test]
async fn remote_tool_reservation_starts_the_page_for_admitted_mcp_clients_that_need_it() {
    let server = serve("200 OK", "", false).await;
    let remote = format!("{}/mcp", server.origin);
    let wrapped = format!("stdio:{}", json!({"url":remote}));
    for (entries, format, streaming, page, remote_page) in [
        (vec!["internal:dice"], 0, false, false, false),
        (vec![r#"stdio:{"command":"node","args":["synthetic.js"]}"#], 0, false, false, true),
        // The page tells the user of an entry that no client can use.
        (vec!["stdio:not json"], 0, false, false, true),
        (vec!["stdio:not json"], 4, false, false, true),
        (vec!["internal:googlesearch"], 0, false, false, true),
        (vec![remote.as_str()], 0, false, false, true),
        (vec!["internal:dice", wrapped.as_str()], 0, false, false, true),
        (vec![remote.as_str()], 18, false, false, true),
        (vec![remote.as_str()], 18, true, false, true),
        (vec![remote.as_str()], 5, true, false, true),
        (vec![remote.as_str()], 4, false, false, true),
        (vec!["internal:dice", remote.as_str(), "internal:fs"], 0, false, true, true),
        (vec!["internal:fs", "internal:aiaccess", "internal:risuai"], 0, false, true, true),
        (vec!["internal:fs"], 18, false, true, true),
        (vec!["internal:fs"], 4, false, true, true),
        (vec!["plugin:synthetic"], 0, false, true, true),
    ] {
        let mut card = fixture();
        let ids: Vec<_> = (0..entries.len()).map(|index| format!("m{index}")).collect();
        card["root"]["modules"] = ids.iter().zip(&entries).map(|(id, url)| json!({"id":id,"mcp":{"url":url}})).collect();
        card["root"]["enabledModules"] = json!(ids);
        card["root"]["useStreaming"] = json!(streaming);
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
        if page { request["host"] = page_host(true); }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let value = serde_json::to_value(&reservation).unwrap();
        assert!(value["ticket"].is_object(), "{entries:?} {reservation:?}");
        assert_eq!(value.get("remoteMcp"), remote_page.then_some(&Value::Bool(true)), "remote page flag: {entries:?}");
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
    assert_eq!((status.phase.clone(), status.output, status.streaming, status.streamed), (Phase::Completed, RouteOutput::Committed, false, false));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(serde_json::from_slice::<Value>(&bodies[0]).unwrap()["stream"], false);
    assert_eq!(harness.messages().last().unwrap()["data"], "Hello \u{e9b8}\u{e9b8}user\u{e9b9}\u{e9b9}.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preset_chain_uses_applied_profile_for_preview_and_send() {
    for echo in [false, true] {
        let server = serve("200 OK", &reply(json!("Preset reply.")), false).await;
        let seed = fixture();
        let mut root = seed["root"].clone();
        root["ollamaURL"] = json!(server.origin);
        root["presetChain"] = json!(" Chosen ");
        root["botPresetsId"] = json!("preset-a");
        root["echoMessage"] = json!("Echo reply.");
        root["echoDelay"] = json!(0);
        let mut character = seed["character"].clone();
        character["chats"] = json!([seed["conversation"]]);
        character["chats"][0]["message"] = seed["messages"].clone();
        let mut presets = [seed["preset"].clone(), seed["preset"].clone()];
        presets[1]["id"] = json!("preset-b");
        presets[1]["name"] = json!("Chosen");
        presets[1]["mainPrompt"] = json!("Chosen main.");
        // Only one of the two profiles calls the server. Resolving against the GUI selection reverses both outcomes.
        presets[usize::from(echo)]["aiModel"] = json!("echo_model");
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
        let commands::Preview::Body { body, .. } = preview else { panic!("chain did not preview") };
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
        assert_eq!(server.requests(), usize::from(!echo));
        if echo {
            assert_eq!(body, "Echo reply.");
        } else {
            let shown: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(shown["body"]["messages"][0]["content"], "Chosen main.");
            let sent: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
            assert_eq!(sent["messages"], shown["body"]["messages"]);
        }
        assert_eq!(harness.messages().last().unwrap()["data"], if echo { "Echo reply." } else { "Preset reply." });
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
        let reservation = harness.reservation().await;
        assert_eq!(server.requests(), 0, "{format}");
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{format} did not reserve: {reservation:?}") };
        let _ = harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        if format != 2 {
            // No provider takes a format that the setting does not offer.
            let failure = status.failure.as_ref().unwrap();
            assert_eq!((status.phase, &failure.category[..], failure.field.as_deref()), (Phase::Failed, "decode", Some("unknown-model")), "{format}");
            assert_eq!(server.requests(), 0, "{format}");
            assert_eq!(harness.messages().len(), before, "{format}");
            continue;
        }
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
async fn reservation_rejects_missing_unknown_and_invalid_intents_before_work() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve().await;
    let revision = harness.revision();
    let journal = || with_store(harness.state(), |store| Ok(generation_journal(store))).unwrap();
    let before = journal();
    let counted = |used: Value| Some(json!({ "kind": "continue", "usedContinueTokens": used }));
    for intent in [
        None,
        Some(json!({})),
        Some(json!({ "kind": "future", "usedContinueTokens": "future format", "extra": true })),
        counted(json!(-1)), counted(json!(1.5)), counted(json!("3")), counted(json!(9_007_199_254_740_993u64)),
    ] {
        let mut request = harness.reserve_request();
        if let Some(intent) = intent { request["intent"] = intent; }
        else { request.as_object_mut().unwrap().remove("intent"); }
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
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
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

fn setup_streamed_user_continue(origin: &str) -> Harness {
    let mut seed = fixture();
    seed["root"]["useStreaming"] = json!(true);
    seed["root"]["autoContinueMinTokens"] = json!(2);
    seed["root"]["customTokenizer"] = json!("tik");
    seed["preset"]["aiModel"] = json!("reverse_proxy");
    seed["preset"]["customAPIFormat"] = json!(0);
    seed["preset"]["proxyRequestModel"] = json!("custom");
    seed["preset"]["customProxyRequestModel"] = json!("synthetic-continue");
    seed["preset"]["forceReplaceUrl"] = json!(format!("{origin}/v1/chat/completions"));
    seed["conversation"]["message"] = json!([{"role":"user","data":"A little","chatId":"target","time":42}]);
    seed["character"]["chats"] = json!([seed["conversation"]]);
    setup_database(seed["root"].take(), seed["preset"].take(), seed["character"].take())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_api_streamed_continue_reports_the_request_id_when_rejected() {
    let server = serve("400 Bad Request", r#"{"error":{"message":"Synthetic bad request."}}"#, false).await;
    let harness = setup_streamed_user_continue(&server.origin);
    let mut request = harness.reserve_request();
    request["intent"] = json!({"kind":"continue"});
    let reservation = harness.reserve_request_value(request).await.unwrap();
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    let generation_id = harness.status(&ticket).await.message_id;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed, "{status:?}");
    assert_eq!(serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap()["stream"], true);
    let wire = serde_json::to_value(&status).unwrap();
    assert_eq!(wire["failure"]["field"], "stream-rejected");
    assert_eq!(wire["messageId"], "target");
    assert_eq!(wire["errorInfo"]["returnedFailure"], true);
    assert_eq!(wire["errorInfo"]["generationId"], generation_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_api_streamed_continue_keeps_the_user_target_across_an_automatic_child() {
    let server = serve("200 OK", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" more\"}}]}\n\ndata: [DONE]\n\n", true).await;
    let harness = setup_streamed_user_continue(&server.origin);
    let mut intent = json!({"kind":"continue"});
    for (index, expected) in ["A little more", "A little more more"].into_iter().enumerate() {
        let mut request = harness.reserve_request();
        request["intent"] = intent.clone();
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("round {index}: {reservation:?}") };
        harness.execute(&ticket).await;
        if index == 0 {
            server.requested(1).await;
            let issued = harness.issued(&ticket).await;
            assert!(issued.streaming);
            assert_eq!(issued.message_id, "target");
            assert_eq!(issued.continued_message_id.as_deref(), Some("target"));
            assert_eq!(issued.generation_info, None);
            server.release();
        }
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, Phase::Completed, "round {index}: {status:?}");
        assert_eq!(status.message_id, "target");
        assert_eq!(status.continued_message_id.as_deref(), Some("target"));
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        assert_eq!(proof.output_message_id.as_deref(), Some("target"));
        let messages = harness.messages();
        assert!(messages[0]["generationInfo"]["generationId"].is_string() && messages[0]["generationInfo"]["generationId"] != "target");
        assert_eq!(messages, [json!({"role":"user","data":expected,"chatId":"target","time":42,
            "generationInfo":messages[0]["generationInfo"],"promptInfo":{}})]);
        let wire = serde_json::to_value(&status).unwrap();
        assert_eq!(wire["speech"], json!([{"text":" more","streamed":true}]));
        if index == 0 {
            intent = wire["followUp"].clone();
            assert_eq!(intent, json!({"kind":"continue","usedContinueTokens":1,"unfinished":true}));
            intent["parentTicket"] = json!(ticket);
        } else { assert!(status.follow_up.is_none()); }
        assert_eq!(harness.execute(&ticket).await.phase, Phase::Completed);
    }
    let requests = server.bodies();
    assert_eq!(requests.len(), 2);
    for (request, text) in requests.iter().zip(["A little", "A little more"]) {
        let body: Value = serde_json::from_slice(request).unwrap();
        assert_eq!(body["stream"], true);
        assert!(body["messages"].as_array().unwrap().iter().any(|row| row["role"] == "user" && row["content"] == text), "{body}");
    }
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
        let server = serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":" Additional text."},"finish_reason":"stop"}]}"#, true).await;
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
        let proof = commands::proof(harness.handle(), ticket).await.unwrap();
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
    let (prefix, suffix) = semantic.split_at(semantic.len() - 1);
    for (streaming, resend) in [(false, true), (true, true), (false, false)] {
        let server = if streaming {
            let first = format!("{}\n", json!({"message":{"role":"assistant","content":prefix},"done":false}));
            let last = format!("{}\n", reply(json!(suffix)));
            loopback::serve_split("200 OK", &last, true, None, Some(first)).await
        } else {
            serve("200 OK", &reply(json!(semantic)), true).await
        };
        let root = json!({"useStreaming":streaming,"autoContinueMinTokens":count + 1,"subModel":"ollama-hosted"});
        let mut effects = vec![
            json!({"type":"v2SetVar","var":"visits","operator":"+=","value":"1","valueType":"value","indent":0}),
            json!({"type":"v2ModifyChat","index":"3","indexType":"value","value":displayed,"valueType":"value","indent":0}),
        ];
        if resend { effects.push(json!({"type":"v2SendAIprompt","indent":0})); }
        let harness = setup_character(&server.origin, root, None, json!({
            "viewScreen":"emotion","emotionImages":[["happy","assets/happy.png"]],
            "lowLevelAccess":true,
            "triggerscript":[{"type":"output","conditions":[],"effect":effects}]
        }));
        let before = harness.messages();
        assert_eq!(before.len(), 3);
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        server.requested(1).await;
        assert_eq!(serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap()["stream"], streaming);
        if streaming {
            let update = commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000), None).await.unwrap();
            assert_eq!(json!(update)["append"], prefix);
        }
        let issued = harness.issued(&ticket).await;
        assert!(issued.follow_up.is_none() && !issued.resend_chat && !issued.emotion_pending);
        assert_eq!(harness.messages(), before);
        server.release();
        let settled = harness.settled(&ticket).await;
        assert_eq!(settled.phase, Phase::Completed, "streaming={streaming}: {settled:?}");
        assert_eq!(settled.output, RouteOutput::Committed);
        let saved = harness.conversation();
        assert_eq!(saved["message"].as_array().unwrap().len(), before.len() + 1);
        assert_eq!(saved["message"][3]["data"], displayed);
        assert_eq!(saved["scriptstate"]["$visits"], "1");
        // The page rechecks Auto Continue first and may still need the trigger's resend if the setting changed.
        let status = serde_json::to_value(&settled).unwrap();
        if resend {
            assert_eq!(status["resendChat"], true, "streaming={streaming}");
            assert!(!settled.emotion_pending, "the trigger requested another send");
        } else {
            assert!(settled.emotion_pending);
            commands::emotion(harness.handle(), ticket.clone(), None).await.unwrap();
            assert!(!harness.status(&ticket).await.emotion_pending, "the page released classification for the continuation");
        }
        assert_eq!(status["followUp"],
            json!({"kind":"continue","usedContinueTokens":count,"unfinished":false}), "streaming={streaming}");
        let replay = harness.execute(&ticket).await;
        assert_eq!(replay.resend_chat, resend);
        assert_eq!(replay.follow_up, settled.follow_up);
        assert_eq!(server.requests(), 1);
        assert_reopened_conversation(harness, saved);
    }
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
    let inlay = card["character"]["inlayViewScreen"] == true;
    let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
    harness.app.manage(commands::OpenAiTestUrl(format!("{}/v1/chat/completions", server.origin)));
    let mut host = page_host(inlay);
    host["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":u32::from(plugin),"replacerBeforeRequest":0,
        "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0});
    let reservation = harness.reservation_with_host(host).await;
    let Reservation::Ticket { ticket, page_calls, .. } = reservation else { panic!("{streamed} {plugin}: {reservation:?}") };
    if inlay { assert!(page_calls); }
    (harness, ticket)
}

/// The answer to a [`rowless`] send.
const ROWLESS_REPLY: &str = r#"{"data":[""]}"#;

/// Select NovelList with a reply that holds no line. It drops a trailing speaker name, here the whole prefix it gives
/// the empty reply.
fn rowless(card: &mut Value) {
    card["preset"]["aiModel"] = json!("novellist");
    card["root"]["novellistAPI"] = json!("synthetic-novellist-key");
    card["root"]["personas"][0]["name"] = json!(format!("{} 「", card["character"]["name"].as_str().unwrap()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_without_a_line_commits_the_resend_of_the_output_trigger() {
    for messages in [json!([{"role":"user","chatId":"prior","data":"Question."}]), json!([])] {
        let server = serve("200 OK", ROWLESS_REPLY, false).await;
        let mut card = fixture();
        rowless(&mut card);
        card["root"]["ttsAutoSpeech"] = json!(true);
        card["character"]["lowLevelAccess"] = json!(true);
        card["character"]["triggerscript"] = json!([{"type":"output","conditions":[],"effect":[
            {"type":"setvar","operator":"=","var":"seen","value":"yes"},
            {"type":"sendAIprompt"}
        ]}]);
        card["conversation"]["message"] = messages.clone();
        card["character"]["chats"] = json!([card["conversation"]]);
        let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
        harness.app.manage(commands::NovelListTestOrigin(server.origin.clone()));
        let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(page_host(false)).await else { panic!("not reserved") };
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
    let issued = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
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
    let proof = commands::proof(harness.handle(), ticket).await.unwrap();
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
async fn inline_images_follow_each_saved_choice_and_stop_before_an_unfinished_alternate() {
    for outcome in [Phase::Completed, Phase::Cancelled, Phase::Failed] {
        assert_inline_images(false, outcome).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_inline_images_wait_for_output_and_keep_the_completed_image_on_stop() {
    for outcome in [Phase::Completed, Phase::Cancelled, Phase::Failed] {
        assert_inline_images(true, outcome).await;
    }
}

async fn assert_inline_images(streamed: bool, outcome: Phase) {
    use super::host_port::HostExchange;
    let first = r#"First <ImgGen="rain">."#;
    let last = r#" Last <ImgGen="sun">."#;
    let primary = "First {{inlay::rain}}.";
    let mut card = fixture();
    card["root"]["ttsAutoSpeech"] = json!(true);
    let character = &mut card["character"];
    character["image"] = json!("assets/captured.png");
    character["viewScreen"] = json!("imggen");
    character["inlayViewScreen"] = json!(true);
    let body = if streamed {
        character.as_object_mut().unwrap().remove("newGenData");
        let code = "function onOutput(id) setChatVar(id, 'seen', getChatData(id, -1)) end";
        character["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        [first, last].into_iter().map(|text| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"content":text}}]})))
            .collect::<String>() + "data: [DONE]\n\n"
    } else {
        character["newGenData"] = json!({"prompt":"draw {{slot}}","negative":"fog"});
        character["triggerscript"] = prefix_trigger()["triggerscript"].take();
        json!({"choices":[{"index":0,"message":{"role":"assistant","content":first}},
            {"index":1,"message":{"role":"assistant","content":r#"Other {{ImgGen="sun"}}."#}}]}).to_string()
    };
    let server = serve("200 OK", &body, false).await;
    let listener = !streamed && outcome == Phase::Completed;
    let (harness, ticket) = reserve_choices_for_card(&server, streamed, listener, card).await;
    let before = harness.messages();
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
    let execute = spawn_execute(&harness, &ticket);
    let mut next = exchange(None, None).await.unwrap();
    let mut held = Value::Null;
    let mut receipt = None;
    for key in ["rain", "sun"] {
        if listener {
            let HostExchange::Call { id, .. } = next else { panic!("expected editoutput for {key}: {next:?}") };
            let call = &serde_json::to_value(&next).unwrap()["call"];
            assert_eq!(call["mode"], "editoutput");
            if key == "sun" { assert_eq!(call["processedChoice"], "First [Generating...]."); }
            let part = json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#});
            next = exchange(Some(id), Some(serde_json::from_value(part).unwrap())).await.unwrap();
        }
        let HostExchange::Call { id, .. } = next else { panic!("{streamed} {outcome:?}: expected {key}, got {next:?}") };
        let (prompt, negative) = if streamed { (format!("best quality, {key}"), "worse quality") } else { (format!("draw {key}"), "fog") };
        assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"image","prompt":prompt,
            "negative":negative,"v2":true,"character":{"chaId":"character","image":"assets/captured.png"}}));
        held = harness.conversation();
        let text = if key == "rain" { first } else { primary };
        assert_eq!(held["message"][before.len()]["data"], format!("{text}{}", if streamed { last } else { "" }), "{key}");
        if streamed {
            // The page shows a placeholder while the saved reply keeps the tag.
            let update = commands::stream(harness.handle(), ticket.clone(), None, Some(0), None).await.unwrap();
            let done = if key == "rain" { "First [Generating...]." } else { primary };
            assert_eq!(serde_json::to_value(&update).unwrap()["append"], format!("{done} Last [Generating...]."), "{key}");
            assert_eq!(held["scriptstate"]["$seen"], format!("{first}{last}"), "image requested before terminal onOutput");
        } else {
            assert_eq!(held["scriptstate"]["$ownedPrefix"], "kept");
        }
        if key == "sun" && outcome != Phase::Completed {
            receipt = commands::proof(harness.handle(), ticket.clone()).await.unwrap().receipts.output;
            assert!(receipt.is_some(), "missing checkpoint before second image");
        }
        if key == "sun" && outcome == Phase::Cancelled {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            let seen = exchange(Some(id), None).await.unwrap();
            assert!(matches!(seen, HostExchange::Cancelled { id: cancelled } if cancelled == id), "{seen:?}");
            next = exchange(None, None).await.unwrap();
            break;
        }
        store_image_alias(&harness, key, "image/png");
        if key == "sun" && outcome == Phase::Failed {
            with_store_mut(harness.state(), |store| store.delete_asset_alias("inlay", key, store.revision()?)).unwrap();
        }
        let reply = json!({"ok":true,"value":format!("{{{{inlay::{key}}}}}")});
        let part = json!({"id":id,"index":0,"last":true,"text":reply.to_string()});
        next = exchange(Some(id), Some(serde_json::from_value(part).unwrap())).await.unwrap();
    }
    assert!(matches!(next, HostExchange::Closed), "unexpected image after {outcome:?}: {next:?}");
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, outcome, "{streamed}: {status:?}");
    assert_eq!(harness.execute(&ticket).await.phase, outcome);
    assert_eq!(server.requests(), 1);
    let saved = harness.conversation();
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(rows.len(), before.len() + 1);
    assert_eq!(&rows[..before.len()], before.as_slice());
    let row = rows.last().unwrap();
    assert_eq!(row["chatId"], held["message"][before.len()]["chatId"]);
    if outcome == Phase::Cancelled {
        assert_eq!(status.cancel_decision, Some(CancelReason::User));
        assert_eq!(status.output, RouteOutput::Committed);
    }
    if outcome != Phase::Completed {
        let proof = commands::proof(harness.handle(), ticket).await.unwrap();
        assert_eq!(proof.receipts.output, receipt, "unfinished image advanced the output receipt");
        assert_eq!(saved, held, "Stop or a deleted image must leave the paid reply intact");
    } else if streamed {
        assert_eq!(row["data"], "First {{inlay::rain}}. Last {{inlay::sun}}.");
        assert_eq!(serde_json::to_value(&status.speech).unwrap(), json!([{"text":format!("{first}{last}"),"streamed":true}]));
    } else {
        assert_eq!(row["data"], primary);
        assert_eq!(serde_json::to_value(&status.speech).unwrap(), json!([
            {"text":"First [Generating...].","streamed":false},{"text":"Other [Generating...].","streamed":false}
        ]));
        let variants = &row["responseVariants"];
        let choices = variants["candidates"].as_array().unwrap();
        assert_eq!(choices.len(), 2);
        assert_eq!(variants["groupId"], row["chatId"]);
        assert_eq!(variants["selectedId"], choices[0]["id"]);
        let group = row["chatId"].as_str().unwrap();
        assert_eq!(choices[0]["id"], format!("{group}:0"));
        assert_eq!(choices[1]["id"], format!("{group}:1"));
        assert_eq!(choices[0]["messages"][0]["data"], primary);
        assert_eq!(choices[1]["messages"][0]["data"], "Other {{inlay::sun}}.");
    }
    assert_reopened_conversation(harness, saved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_null_inline_image_does_not_request_an_extra_continuation() {
    use super::host_port::HostExchange;
    let count = crate::native_tokenizer::count_generation_text(
        risunest_tokenizer::tiktoken::Encoding::Cl100kBase, "Look [Generating...]").unwrap();
    let server = serve("200 OK", &reply(json!(r#"Look <ImgGen="rain">"#)), false).await;
    let harness = setup_character(&server.origin, json!({"autoContinueMinTokens":count,"autoContinueChat":true}), None,
        json!({"viewScreen":"imggen","inlayViewScreen":true,"newGenData":{"prompt":"{{slot}}","negative":"fog"}}));
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("expected inline image: {reservation:?}") };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
    let execute = spawn_execute(&harness, &ticket);
    let call = exchange(None, None).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("expected image: {call:?}") };
    assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "image");
    let part = json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true,"value":"null"}"#});
    let next = exchange(Some(id), Some(serde_json::from_value(part).unwrap())).await.unwrap();
    assert!(matches!(next, HostExchange::Closed), "unexpected request after null image: {next:?}");
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{status:?}");
    assert_eq!(harness.messages().last().unwrap()["data"], "Look ");
    assert!(status.follow_up.is_none(), "removing the failed image must not trigger another model request");
    assert_eq!(server.requests(), 1);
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
    let response = "Moon 🌙.";
    for (streamed, lost, continuing, stop_reroll) in [
        (false, false, false, false), (true, false, false, false), (false, true, false, false),
        (true, false, true, false), (false, false, false, true),
    ] {
        let server = serve("200 OK", &(reply(json!(response)) + "\n"), stop_reroll).await;
        if stop_reroll { server.release_through(1); }
        let messages = continuing.then(|| json!([{"role":"user","data":"See ","chatId":"target"}]));
        let primary = if continuing { "See Moon 🌙." } else { response };
        let settings = json!({"useStreaming":streamed,"ttsAutoSpeech":true,
            "igpPrompt":"<|im_start|>user {{lastmessage}}","subModel":"ollama-hosted"});
        let harness = if stop_reroll { setup_reroll(&server.origin, settings) } else { setup(&server.origin, settings, messages) };
        let mut request = harness.reserve_request();
        request["host"] = page_host(true);
        if continuing { request["intent"] = json!({"kind":"continue"}); }
        let Reservation::Ticket { ticket, page_calls: true, .. } = harness.reserve_request_value(request).await.unwrap()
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
        if continuing {
            assert_eq!(first.message_id, "target");
            let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
            assert_eq!(proof.output_message_id.as_deref(), Some("target"));
        }
        assert_eq!(serde_json::to_value(&first.speech).unwrap(), json!([{"text":response,"streamed":streamed}]));
        assert_eq!(harness.messages().last().unwrap()["data"], primary);
        if lost {
            commands::host_exchange(harness.handle(), ticket.clone(), uuid::Uuid::new_v4().to_string(), false, None, None, None).await.unwrap();
        } else {
            let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
            exchange(Some(id), Some(answer), None).await.unwrap();
        }
        if stop_reroll {
            server.requested(2).await;
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        }
        let _ = bounded(execute).await.unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, if lost { Phase::Failed } else { Phase::Completed }, "{status:?}");
        let rows = harness.messages();
        assert_eq!(rows.last().unwrap()["data"], if lost || stop_reroll { primary.to_owned() } else { format!("{primary}{response}") });
        if stop_reroll {
            // IGP preserves its presented primary as Completed even when the user stopped the second request.
            assert!(!status.reroll_pending);
            harness.state().claim_renderer_document("2-reopened").unwrap();
            let before = harness.conversation();
            assert_eq!(before["rerollRecovery"]["outputs"][status.message_id.as_str()], *rows.last().unwrap());
            assert_eq!(finish_reroll(&harness, &ticket, "recover", "2-reopened").await.unwrap(), json!({"kind":"released"}));
            assert_eq!(harness.conversation(), before);
            assert!(harness.active().await.is_empty());
        }
        if continuing {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["chatId"], "target");
        }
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
    let character = json!({
        "viewScreen":"emotion",
        "emotionImages":[["Happy","assets/happy.png"],["Sad","assets/sad.png"],["Curious","assets/curious.png"]],
        "customscript":[
            {"type":"editprocess","in":"Second question","out":"@@emo Curious"},
            {"type":"editoutput","in":"cry","out":"@@emo Sad"},{"type":"editoutput","in":"smile","out":"@@emo Happy"}
        ]
    });
    let harness = setup_character(&server.origin, json!({"subModel":"ollama-hosted"}), None, character.clone());
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false });
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host.clone()).await else { panic!("the send should reserve") };
    harness.execute(&ticket).await;
    server.requested(1).await;
    let issued = serde_json::to_value(harness.issued(&ticket).await).unwrap();
    assert_eq!(issued["processEmotions"], json!(["Curious"]));
    assert_eq!(issued.get("emotions"), None);
    server.release();
    let settled = harness.settled(&ticket).await;
    assert_eq!((settled.phase.clone(), settled.output), (Phase::Completed, RouteOutput::Committed));
    let terminal = serde_json::to_value(&settled).unwrap();
    assert_eq!(terminal["processEmotions"], json!(["Curious"]));
    assert_eq!(terminal["emotions"], json!(["Sad", "Happy"]));
    assert!(!settled.emotion_pending, "output scripts already chose an emotion");
    assert_eq!(harness.execute(&ticket).await.emotions, settled.emotions);
    bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
    commands::forget_host(&ticket);
    let reopened = serde_json::to_value(harness.status(&ticket).await).unwrap();
    assert_eq!(reopened.get("processEmotions"), None);
    assert_eq!(harness.messages().last().unwrap()["data"], "I smile, then I cry.");
    assert_eq!(server.requests(), 1);

    // Only the done frame carries text. Lose the write acknowledgement and fail its first resolution.
    let server = serve("200 OK", &(reply(json!("I smile, then I cry.")) + "\n"), false).await;
    let harness = setup_character(&server.origin, json!({"useStreaming":true,"subModel":"ollama-hosted"}), None, character);
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("the stream should reserve") };
    commands::wrap_segment(&ticket, 7, Box::new(|store, work| { work(store); Err(crate::persistent_store::StoreError::CommitBusy) }));
    commands::wrap_segment(&ticket, 8, Box::new(|_, _| Err(crate::persistent_store::StoreError::CommitBusy)));
    harness.execute(&ticket).await;
    let settled = harness.settled(&ticket).await;
    assert_eq!((settled.phase.clone(), settled.output), (Phase::Completed, RouteOutput::Committed));
    let recovered = serde_json::to_value(&settled).unwrap();
    assert_eq!(recovered["streamEmotions"], json!({"count":2,"names":["Sad","Happy"]}));
    assert_eq!(recovered.get("emotions"), None);
    assert_eq!(harness.messages().last().unwrap()["data"], "I smile, then I cry.");
    bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
    commands::forget_host(&ticket);
    assert!(harness.status(&ticket).await.stream_emotions.is_none());
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_extends_the_disabled_base_the_start_trigger_exposes() {
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-continue.json")).unwrap();
    // The trigger writes the row that a cut leaves last. The reply's own pass runs the macro of the row it extends.
    for (value, expected) in [("Changed during Start:", "Changed during Start: continued."),
        ("{{upper::changed}} during Start:", "CHANGED during Start: continued.")] {
        let server = serve("200 OK", &reply(json!(" continued.")), false).await;
        let mut messages = capture["messages"].clone();
        messages[2]["disabled"] = json!(true);
        let harness = setup_character(&server.origin, json!({}), Some(messages), json!({
            "defaultVariables": format!("continueBase={value}"),
            "triggerscript":[{"type":"start","conditions":[],"effect":[
                {"type":"v2ModifyChat","index":"2","indexType":"value","value":"continueBase","valueType":"var","indent":0},
                {"type":"v2CutChat","start":"0","startType":"value","end":"3","endType":"value","indent":0}
            ]}]
        }));
        let before = harness.messages();
        let mut request = harness.reserve_request();
        request["intent"] = json!({ "kind": "continue" });
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
        harness.execute(&ticket).await;
        let settled = harness.settled(&ticket).await;
        assert_eq!(settled.phase, Phase::Completed, "{value}: {:?}", settled.failure);
        assert_eq!(settled.continued_message_id.as_deref(), before[2]["chatId"].as_str());
        let rows = harness.messages();
        assert_eq!(rows.len(), before.len() - 1);
        assert_eq!(rows[..2], before[..2]);
        assert_eq!(rows[2]["data"], expected);
        assert_eq!(rows[2]["chatId"], settled.message_id);
        assert_eq!(server.requests(), 1);
    }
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
        (Phase::Failed, RouteDispatch::None, Some(("invalid".into(), Some("cbs-local-time".into())))));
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
    let mut request = harness.reserve_request();
    request["host"] = host.clone();
    let error = harness.reserve_request_value(request).await.unwrap_err();
    assert!(error.to_string().contains("invalid:plugins"), "{error}");
    host["plugins"] = json!({ "settled": false, "editProcess": 0, "editOutput": 1, "replacerBeforeRequest": 0,
        "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0 });
    let mut request = harness.reserve_request();
    request["host"] = host.clone();
    let error = harness.reserve_request_value(request).await.unwrap_err();
    assert!(error.to_string().contains("invalid:plugins"), "{error}");
    assert!(harness.active().await.is_empty());
    host["plugins"]["settled"] = json!(true);
    host["plugins"]["chatOutput"] = json!(1);
    assert!(matches!(harness.reservation_with_host(host).await, Reservation::Ticket { .. }));
    assert_eq!(server.requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display_listeners_leave_an_ordinary_send_native() {
    let body = reply(json!("Synthetic stream reply.")) + "\n";
    for (streaming, deferred, code) in [
        (true, false, "listenEdit('editDisplay', function(id, value) return value end)"),
        (true, false, "editDisplayFuncs[1] = function(id, value) return value end"),
        (true, false, "listenEdit('editInput', function(id, value) return value end)"),
        (false, false, "listenEdit('editDisplay', function(id, value) return value end)"),
        (true, true, "listenEdit('editDisplay', function(id, value) return value end)"),
    ] {
        let server = serve("200 OK", &body, true).await;
        let character = json!({"triggerscript":[
            {"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}
        ]});
        let harness = setup_character(&server.origin, json!({"useStreaming":streaming,"streamingDeferDisplayProcessing":deferred}), None, character);
        let revision = harness.revision();
        let reserved = harness.reservation_with_host(page_host(false)).await;
        assert_eq!(harness.revision(), revision);
        assert_eq!(server.requests(), 0);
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
        let shown = wire["generationInfo"].clone();
        server.requested(1).await;
        server.release();
        let settled = harness.settled(&ticket).await;
        assert_eq!((settled.phase, settled.generation_info), (Phase::Completed, None));
        let messages = harness.messages();
        let mut stored = messages.last().unwrap()["generationInfo"].clone();
        stored.as_object_mut().unwrap().retain(|name, _| shown.get(name).is_some());
        assert!(shown["model"].as_str().is_some_and(|model| !model.is_empty()), "{shown}");
        assert_eq!(stored, shown);
        assert_eq!(messages.last().unwrap()["data"], "Synthetic stream reply.");
        assert_eq!(messages.last().unwrap()["time"], time);
        assert_eq!(server.requests(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_module_display_leaves_the_stored_reply() {
    use crate::render_display_regex::tests::{on_stack, stored_module_display};
    use Delivery::*;
    #[derive(Clone, Copy, Debug)]
    enum Delivery { Buffered, Continue, Deferred, Recovery, Live, Unselected }

    let code = r#"
        listenEdit("editOutput", function(id, value) return value .. " [output]" end)
        listenEdit("editDisplay", function(id, value) return value .. " [display]" end)
    "#;
    let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-continue.json")).unwrap();
    for delivery in [Buffered, Continue, Deferred, Recovery, Live, Unselected] {
        let streaming = !matches!(delivery, Buffered | Continue);
        let selected = !matches!(delivery, Unselected);
        let recovery = matches!(delivery, Recovery);
        let continuing = matches!(delivery, Continue);
        let server = serve("200 OK", &(reply(if continuing { capture["reply"].clone() } else { json!("Answer.") }) + "\n"), false).await;
        let root = json!({"useStreaming":streaming, "streamingDeferDisplayProcessing":matches!(delivery, Deferred),
            "enabledModules":if selected { vec!["edits"] } else { vec![] }, "modules":[{"id":"edits","trigger":[
                {"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}
            ]}]});
        let harness = setup(&server.origin, root, continuing.then(|| capture["messages"].clone()));
        let mut request = harness.reserve_request();
        request["host"] = page_host(false);
        if continuing { request["intent"] = json!({"kind":"continue"}); }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{delivery:?}: {reservation:?}"); };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{delivery:?}: {:?}", status.failure);
        let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(body["stream"], streaming, "{delivery:?}");
        let saved = harness.messages();
        if continuing { assert_eq!(saved.len(), capture["messages"].as_array().unwrap().len()); }
        let text = if continuing { capture["output"].as_str().unwrap() } else { "Answer." };
        let expected = if selected { format!("{text} [output]") } else { text.to_owned() };
        assert_eq!(saved.last().unwrap()["data"], expected, "{delivery:?}");
        let app = harness.handle();
        on_stack(move || {
            let rendered = with_store(app.state(), |store| Ok(stored_module_display(store, recovery))).unwrap();
            let display = if selected && !recovery { format!("{expected} [display]") } else { expected };
            assert_eq!(rendered, display, "{delivery:?}");
        });
        assert_eq!(harness.messages(), saved);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skipped_output_regex_reports_a_timeout_on_the_completed_ticket() {
    let server = serve("200 OK", &reply(json!("seed")), true).await;
    let mut card = fixture();
    card["root"]["ollamaURL"] = json!(server.origin);
    card["conversation"]["message"] = card["messages"].clone();
    card["conversation"]["scriptstate"]["$nested"] = json!(format!("{}seed{}", "(?:".repeat(300), ")".repeat(300)));
    card["character"]["chats"] = json!([card["conversation"]]);
    card["character"]["customscript"] = json!([
        {"type":"editoutput","in":"{{getvar::nested}}","out":"bad","ableFlag":true,"flag":"gi<cbs>"},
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

/// A trigger's pattern past what the engine compiles acts as one JavaScript rejects, and the user learns of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trigger_pattern_past_the_engine_limits_is_invalid_and_reported() {
    let nested = format!("{}a{}", "(?:".repeat(300), ")".repeat(300));
    for (pattern, notice) in [("(", None), (nested.as_str(), Some(&json!(true)))] {
        for phase in ["start", "request", "output"] {
            let server = serve("200 OK", &reply(json!("Answer.")), false).await;
            let mut effects = vec![json!({"type":"v2RegexTest","value":"a","valueType":"value","regex":pattern,"regexType":"value",
                "flags":"","flagsType":"value","outputVar":"matched","indent":0})];
            if phase == "request" {
                effects.push(json!({"type":"v2SetRequestState","index":"0","indexType":"value","value":"matched","valueType":"var","indent":0}));
            }
            let harness = setup_character(&server.origin, json!({}), None,
                json!({"triggerscript":[{"comment":"","type":phase,"conditions":[],"effect":effects}]}));
            let ticket = harness.reserve().await;
            harness.execute(&ticket).await;
            let settled = harness.settled(&ticket).await;
            assert_eq!(settled.phase, Phase::Completed, "{phase}: {:?}", settled.failure);
            assert_eq!(serde_json::to_value(&settled).unwrap().get("regexTimeoutNotice"), notice, "{phase}");
            let matched = if phase == "request" {
                serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap()["messages"][0]["content"].clone()
            } else { harness.conversation()["scriptstate"]["$matched"].clone() };
            assert_eq!(matched, "0", "{phase}");
        }
    }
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
        function onStart(id)
            error("Synthetic start failure.")
        end
    "#), card(r#"
        listenEdit("editRequest", function(id, value)
            setChatVar(id, "requestLength", tostring(#value))
            value[#value].content = value[#value].content .. " [lua after error]"
            return value
        end)
    "#), json!({"comment":"named","type":"manual","conditions":[],
        "effect":[{"type":"triggerlua","code":"function named(id) error('Synthetic named failure.') end"}]}),
        json!({"comment":"","type":"start","conditions":[],"effect":[{"type":"v2RunTrigger","target":"named","indent":0}]})]});
    // Each way that turns a module on. One copy of a module is off, and two others are both on.
    let module = |id: &str, name: &str, message: &str| json!({"id":id,"namespace":format!("{id}-space"),"name":name,"trigger":[
        card(&format!(r#"listenEdit("editRequest", function() error("{message}") end)"#))]});
    let mut character = character;
    character["modules"] = json!(["first"]);
    let root = json!({"enabledModules":["second"],"modules":[
        module("off", "Synthetic module that is off", "Synthetic module failure."),
        module("failing", "Synthetic module", "Synthetic module failure."),
        module("first", "Synthetic first copy", "Synthetic copied failure."),
        module("second", "Synthetic second copy", "Synthetic copied failure.")]});
    let harness = setup_character_with_preset(&server.origin, root, json!({"moduleIntergration":"failing-space"}), None, character);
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
    let shown = serde_json::to_value(&issued).unwrap();
    assert_eq!(shown["luaRequestNotice"], json!({"errors":[
        {"script":"Synthetic character","message":"[string \"...\"]:4: Synthetic request listener failure."},
        {"script":"Synthetic module","message":"[string \"...\"]:1: Synthetic module failure."},
        {"message":"[string \"...\"]:1: Synthetic copied failure."}]}));
    assert_eq!(shown["toolAlerts"], json!(["Lua (start)\n[string \"...\"]:7: Synthetic start failure.",
        "Lua (named)\n[string \"...\"]:1: Synthetic named failure."]));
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
async fn a_preview_carries_the_errors_of_its_scripts() {
    let server = serve("200 OK", &reply(json!("Synthetic reply.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, start_trigger(json!([{"type":"triggerlua","code":r#"
        function onStart(id)
            error("Synthetic start failure.")
        end
        listenEdit("editRequest", function(id, value)
            error("Synthetic request listener failure.")
        end)
    "#}])));
    for kind in ["prompt", "body"] {
        let mut request = harness.reserve_request();
        request["kind"] = json!(kind);
        let preview = commands::preview(harness.handle(), serde_json::from_value(request).unwrap()).await.unwrap();
        assert_eq!(serde_json::to_value(preview).unwrap()["scripts"], json!({"errors":[
            "Lua (start)\n[string \"...\"]:3: Synthetic start failure.",
            "Lua (editRequest)\n[string \"...\"]:6: Synthetic request listener failure."]}), "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_assigns_history_ids_without_writing() {
    use crate::persistent_store::generation::preparation_tests::recap_rows;
    let server = serve("200 OK", &reply(json!("Synthetic reply.")), false).await;
    let messages = json!([
        {"role":"char","data":"Removed.","chatId":"removed"},
        {"role":"user","data":"Missing."},
        {"role":"char","data":"Empty.","chatId":""},
        {"role":"user","data":"First.","chatId":"shared"},
        {"role":"char","data":"Second.","chatId":"shared"}
    ]);
    // The trigger sees a new ID only for the missing one. History must use the positions after removal.
    let code = r#"
        function onStart(id)
            removeChat(id, 0)
            local chat = getFullChat(id)
            setChat(id, 0, "Start " .. (chat[1].chatId or "missing") .. "/" .. (chat[2].chatId or "missing"))
            addChat(id, "user", "Appended.")
        end
    "#;
    let character = json!({"depth_prompt":{"depth":1,"prompt":"Recap {{history}}"},
        "triggerscript":[{"comment":"","type":"start","conditions":[],
        "effect":[{"type":"triggerlua","code":code}]}]});
    let harness = setup_character(&server.origin, json!({}), Some(messages), character);
    let before = harness.conversation();
    let revision = harness.revision();
    let mut ids = BTreeSet::new();
    let mut fresh = |id: &Value| {
        let id = id.as_str().unwrap();
        let uuid = uuid::Uuid::parse_str(id).unwrap();
        assert_eq!(uuid.get_version_num(), 4);
        assert!(ids.insert(uuid));
    };
    let mut request = harness.reserve_request();
    request["kind"] = json!("prompt");
    let commands::Preview::Prompt { prompt, .. } = commands::preview(harness.handle(), serde_json::from_value(request).unwrap()).await.unwrap()
        else { panic!("expected prompt preview") };
    let prompt: Vec<Value> = serde_json::from_str(prompt.get()).unwrap();
    let rows: Vec<_> = prompt.iter().filter(|row| row["role"] != "system" && row["memo"].is_string()).collect();
    assert_eq!(rows.len(), 5);
    fresh(&rows[0]["memo"]);
    fresh(&rows[1]["memo"]);
    fresh(&rows[4]["memo"]);
    assert_eq!(rows[0]["content"], format!("Start {}/", rows[0]["memo"].as_str().unwrap()));
    assert_eq!(rows[1]["content"], "Empty.");
    assert_eq!(rows[2]["memo"], "shared");
    assert_eq!(rows[3]["memo"], "shared");
    assert_eq!(rows[4]["content"], "Appended.");
    let recap = recap_rows(&prompt);
    assert_eq!(recap.len(), rows.len());
    for (message, row) in recap.iter().zip(rows) {
        assert_eq!(message["chatId"], row["memo"]);
        assert_eq!(message["data"], row["content"]);
    }
    assert_eq!(harness.revision(), revision);
    assert_eq!(harness.conversation(), before);
    assert!(harness.active().await.is_empty());
    assert_eq!(server.requests(), 0);

    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    let saved = harness.messages();
    assert_eq!(saved.len(), 6);
    fresh(&saved[0]["chatId"]);
    fresh(&saved[1]["chatId"]);
    fresh(&saved[4]["chatId"]);
    assert_eq!(saved[4]["data"], "Appended.");
    assert_eq!(saved[0]["data"], format!("Start {}/", saved[0]["chatId"].as_str().unwrap()));
    assert_eq!(saved[1]["data"], "Empty.");
    assert_eq!(&saved[2..4], &before["message"].as_array().unwrap()[3..]);
    assert_eq!(server.requests(), 1);
    let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    let sent = body["messages"].as_array().unwrap();
    assert!(sent.iter().any(|row| row["content"] == saved[0]["data"]));
    assert_eq!(recap_rows(sent), saved[..5]);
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
        for outcome in ["unchanged", "thrown", "lost", "released", "result", "stop"] {
            assert_request_hook_outcome(stage, capture_field, kind, paid, outcome).await;
        }
    }
}

// The page still reads the reply's status, but its exchange died and it could not say so. The core must not wait for
// ever, while a frozen page keeps its step.
#[tokio::test]
async fn a_paid_reply_outlives_a_frozen_page_and_a_page_that_no_longer_serves_its_plugins() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let harness = setup(&server.origin, json!({}), None);
    let mut host = page_host(true);
    host["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":1,
        "chatOutput":0,"bodyIntercepters":0});
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("the send reserves") };
    harness.execute(&ticket).await;
    let consumer = uuid::Uuid::new_v4().to_string();
    let call = commands::host_exchange(harness.handle(), ticket.clone(), consumer, true, None, None, Some(25_000)).await.unwrap();
    assert!(matches!(call, super::host_port::HostExchange::Call { .. }), "{call:?}");
    for _ in 0..2 {
        silent_page().await;
        assert_eq!(harness.status(&ticket).await.phase, Phase::Running);
    }
    silent_page().await;
    let status = harness.settled(&ticket).await;
    let failure = status.failure.unwrap();
    assert_eq!((status.phase, failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()),
        (Phase::Failed, "plugin", Some("lost"), Some("replacer-after")));
    assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
    assert_eq!(server.requests(), 1);
}

fn request_trigger(content: &str) -> Value {
    json!({"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetVar","operator":"=","var":"requestOnly","value":content,"valueType":"value","indent":0},
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"requestOnly","valueType":"var","indent":0}
    ]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_module_request_trigger_rewrites_the_wire_without_a_plugin() {
    let server = serve("200 OK", &reply(json!("Synthetic reply.")), false).await;
    let assets: Vec<_> = (0..512).map(|i| json!([format!("sky{i}"),"assets/mountain.png","png"])).collect();
    let mut selected = request_trigger("Selected. {{moduleassetlist::photos}}");
    selected["effect"].as_array_mut().unwrap().extend([
        json!({"type":"v2Calculate","expression":"@g+2","expressionType":"value","outputVar":"total","indent":0}),
        json!({"type":"v2SetRequestState","index":"1","indexType":"value","value":"total","valueType":"var","indent":0}),
    ]);
    let root = json!({"globalChatVariables":{"g":"40"},"enabledModules":["active"],"modules":[
        {"id":"active","namespace":"photos","trigger":[selected],"assets":assets},
        {"id":"inactive","trigger":[request_trigger("Inactive.")]}
    ]});
    let harness = setup(&server.origin, root, None);
    let before = harness.conversation();
    let ticket = harness.reserve().await;
    let exchange = commands::host_exchange(harness.handle(), ticket.clone(), uuid::Uuid::new_v4().to_string(),
        true, None, None, None).await.unwrap();
    assert!(matches!(exchange, super::host_port::HostExchange::Closed));
    harness.execute(&ticket).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    assert_eq!(server.requests(), 1);
    let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    let names = Value::Array(assets.into_iter().map(|row| row[0].clone()).collect());
    assert_eq!(body["messages"][0]["content"], format!("Selected. {names}"));
    assert_eq!(body["messages"][1]["content"], "42");
    let saved = harness.conversation();
    assert_eq!(saved["scriptstate"], before["scriptstate"]);
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(&rows[..rows.len() - 1], before["message"].as_array().unwrap().as_slice());
    assert_eq!(rows.last().unwrap()["data"], "Synthetic reply.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_request_patches_survive_dispatch_and_reach_response_processing() {
    for windowed in [false, true] {
        assert_main_request_patch(windowed).await;
    }
}

async fn assert_main_request_patch(windowed: bool) {
    use super::host_port::HostExchange;

    let body = reply(json!("Bridge {{getvar::bridge}}, review {{getvar::review}}."));
    let server = serve("200 OK", &body, false).await;
    let mut found = request_trigger("Bridge {{getvar::bridge}} at {{lastmessageid}}. Found.");
    found["conditions"] = json!([{"type":"exists","type2":"loose","value":"First question.","depth":"3"}]);
    let card = json!({"triggerscript":[request_trigger("Bridge {{getvar::bridge}} at {{lastmessageid}}."), found]});
    let harness = setup_character(&server.origin, json!({}), dialog_messages(windowed), card);
    let mut history = harness.messages();
    let mut variables = harness.conversation()["scriptstate"].clone();
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 },
        "regexExcluded": false, "plugins": { "settled": true, "editProcess": 0, "editOutput": 0,
            "replacerBeforeRequest": 1, "replacerAfterRequest": 1, "chatOutput": 0, "bodyIntercepters": 0 } });
    let mut request = harness.reserve_request();
    request["host"] = host;
    if windowed { request["historyWindow"] = json!({"multiplier":1.0}); }
    let reservation = harness.reserve_request_value(request).await.unwrap();
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("windowed={windowed}: {reservation:?}"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(),
        true, holding, answer, Some(25_000));
    harness.execute(&ticket).await;
    let mut next = exchange(None, None).await.unwrap();
    let mut previous = None;
    for (kind, requests, field, value, variable, setting) in [
        ("replacerBeforeRequest", 0, "__translation", "record", "$bridge", "on"),
        ("replacerAfterRequest", 1, "__summary", "late", "$review", "done"),
    ] {
        let HostExchange::Call { id, .. } = next else { panic!("expected {kind}, received {next:?}"); };
        let wire = serde_json::to_value(&next).unwrap();
        assert_eq!(wire["call"]["kind"], kind);
        assert_eq!(wire["call"]["mainRequest"], true, "{kind}");
        assert_eq!(harness.issued(&ticket).await.dispatch, RouteDispatch::Issued);
        assert_eq!(server.requests(), requests);
        history[0][field] = json!(value);
        variables[variable] = json!(setting);
        let revision = harness.revision();
        let patch = json!({
            "requestId": uuid::Uuid::new_v4().to_string(), "expectedRevision": revision,
            "characterId": "character", "conversationId": "conversation",
            "unitMutations": [{ "type": "set", "key": r#"["conversation","character","conversation","scriptstate"]"#, "value": variables }],
            "conversations": [{ "type": "replace-range", "characterId": "character", "conversationId": "conversation",
                "start": 0, "deleteCount": 1, "messages": [history[0]] }]
        });
        let apply = |holding| commands::request_patch(harness.handle(), ticket.clone(), consumer.clone(), holding,
            serde_json::from_value(patch.clone()).unwrap());
        if let Some(stale) = previous {
            assert!(apply(stale).await.is_err(), "the answered beforeRequest cannot use the afterRequest grant");
            assert_eq!(harness.revision(), revision);
        }
        let committed = apply(id).await.unwrap();
        assert_eq!(harness.revision(), committed);
        let saved = harness.conversation();
        assert_eq!(saved["message"].as_array().unwrap(), &history, "{kind}");
        assert_eq!(saved["scriptstate"], variables, "{kind}");
        let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": r#"{"ok":true}"# })).unwrap();
        previous = Some(id);
        next = exchange(Some(id), Some(answer)).await.unwrap();
    }
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.output), (Phase::Completed, RouteOutput::Committed));
    assert_eq!(server.requests(), 1);
    let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    let expected = if windowed { "Bridge on at 2." } else { "Bridge on at 2. Found." };
    assert_eq!(body["messages"][0]["content"], expected, "windowed={windowed}");
    assert_eq!(body["messages"].to_string().contains("First question."), !windowed);
    let saved = harness.conversation();
    assert_eq!(saved["scriptstate"], variables);
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(rows.len(), history.len() + 1);
    assert_eq!(&rows[..history.len()], history.as_slice());
    assert_eq!(rows.last().unwrap()["data"], "Bridge on, review done.");
    assert_eq!(rows.last().unwrap()["chatId"], status.message_id);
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
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.streaming, status.streamed), (Phase::Completed, false, true));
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
        // The page is still there but can no longer serve, so the same reply must not wait for it.
        "released" => {
            for answer in ["idle", "closed"] {
                let released = commands::release_host(harness.handle(), ticket.clone()).await.unwrap();
                assert_eq!(serde_json::to_value(&released).unwrap()["state"], answer, "{stage}");
            }
        }
        "stop" => {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            let released = commands::release_host(harness.handle(), ticket.clone()).await.unwrap();
            assert!(matches!(released, super::host_port::HostExchange::Closed), "{stage}: a stopped reply lost nothing");
        }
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
        let mut messages = harness.messages();
        // The provider was paid, so a page that goes away with its handlers leaves the reply as it came.
        let lost = matches!(outcome, "lost" | "released");
        if lost && paid == 1 {
            let reply = messages.pop().unwrap();
            assert_eq!((&reply["role"], &reply["data"]), (&json!("char"), &json!("Synthetic response.")));
        }
        assert_eq!(messages, before, "{stage}: {outcome}");
        assert_eq!(server.requests(), paid, "{stage}: {outcome}");
        if outcome == "stop" {
            assert_eq!(status.phase, Phase::Cancelled);
            assert!(status.failure.is_none());
        } else {
            assert_eq!(status.phase, Phase::Failed);
            let failure = status.failure.unwrap();
            assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()),
                ("plugin", Some(if lost { "lost" } else { outcome }), Some(stage)));
            assert_eq!(failure.sdk_message.as_deref(), match outcome {
                "thrown" => Some("Synthetic failure verbatim."),
                _ if lost => Some("Plugin sandbox terminated"),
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
    // The reply is accepted, so a later list does not reject it.
    let updates = uuid::Uuid::new_v4().to_string();
    let update = commands::update_preparation_bans(harness.handle(), ticket.clone(), updates, vec!["Latin".into()]).await.unwrap();
    assert!(matches!(update, HostExchange::Idle), "{outcome}: {update:?}");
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
    assert_eq!(server.requests(), 1, "{outcome}");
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
    for (fail, structured) in [(false, false), (true, false), (false, true)] {
        let main_answer = if structured { "answer" } else { "Main answer." };
        let main = serve("200 OK", &reply(json!(main_answer)), false).await;
        let sub = if fail { serve("400 Bad Request", r#"{"error":{"message":"Synthetic rejection"}}"#, false).await }
            else if structured {
                serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":"{\"answer\":\"Sub answer.\"}"}}]}"#, false).await
            }
            else { serve("200 OK", &completion("Sub answer.").to_string(), false).await };
        let data = fixture();
        let mut root = data["root"].clone();
        root["ollamaURL"] = json!(main.origin);
        root["autofillRequestUrl"] = json!(false);
        let mut preset = data["preset"].clone();
        preset["subModel"] = json!("reverse_proxy");
        preset["customAPIFormat"] = json!(if structured { 0 } else { 2 });
        if structured {
            preset["jsonSchemaEnabled"] = json!(true);
            preset["strictJsonSchema"] = json!(true);
            preset["jsonSchema"] = json!("interface Reply {\n    {{getvar::first}}: string;\n}");
            preset["extractJson"] = json!("{{getvar::first}}");
        }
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
        let mut request = harness.reserve_request();
        // The schema reads a windowed conversation as it reads a complete one.
        if structured { request["historyWindow"] = json!({"multiplier":1.0}); }
        let ticket = match harness.reserve_request_value(request).await.unwrap() {
            Reservation::Ticket { ticket, .. } => ticket,
            other => panic!("not reserved: {other:?}"),
        };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.dispatch), (Phase::Completed, RouteDispatch::Issued), "{:?}", status.failure);
        assert_eq!(harness.execute(&ticket).await.ticket, ticket);
        assert_eq!((main.requests(), sub.requests()), (2, 1));
        // The message view lists the request of the reply, not those of its trigger.
        let reply_id = harness.messages().last().unwrap()["generationInfo"]["generationId"].as_str().unwrap().to_owned();
        let shown = commands::requests(harness.handle(), reply_id.clone()).await.unwrap();
        assert_eq!(shown.iter().map(|request| request.body.as_bytes()).collect::<Vec<_>>(), [&*main.bodies()[1]]);
        let first: Value = serde_json::from_slice(&main.bodies()[0]).unwrap();
        assert_eq!(first["messages"], json!([{"role":"system","content":"Brief"},{"role":"user","content":"Hello"}]));
        assert_eq!(first["stream"], false);
        let second: Value = serde_json::from_slice(&sub.bodies()[0]).unwrap();
        assert_eq!(second["model"], "synthetic-proxy");
        assert!(second["messages"].to_string().contains(main_answer));
        if structured {
            assert_eq!(second["response_format"], json!({"type":"json_schema","json_schema":{
                "name":"format","strict":true,"schema":{"$schema":"https://json-schema.org/draft/2020-12/schema",
                    "type":"object","additionalProperties":false,"properties":{"answer":{"type":"string"}},"required":["answer"]}
            }}));
        }
        assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$first":main_answer,
            "$second":if fail { "null" } else { "Sub answer." }}));
        assert_eq!(harness.messages().last().unwrap()["data"], main_answer);
        // A reset and a restore close the library, and the requests go with it.
        let maintenance = if fail { harness.state().acquire_cleanup_maintenance(Duration::from_secs(30)) }
            else { harness.state().acquire_device_maintenance() }.unwrap();
        harness.state().reopen_under_maintenance(&maintenance, harness._directory.path()).unwrap();
        drop(maintenance);
        assert_eq!(commands::requests(harness.handle(), reply_id).await.unwrap(), []);
    }
}

#[tokio::test]
async fn a_start_trigger_script_that_does_not_load_shows_the_reason_and_records_only_its_cause() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None,
        start_trigger(json!([{"type":"triggerlua","code":"error('Synthetic private script error secret=synthetic-value')"}])));
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.dispatch), (Phase::Failed, RouteDispatch::None));
    assert_eq!(status.preparation_error, Some(super::inputs::PreparationError::Invalid("trigger-error".into())));
    let failure = status.failure.unwrap();
    assert_eq!((failure.category.as_str(), failure.field.as_deref()), ("sdk", Some("trigger-error")));
    let shown = failure.sdk_message.unwrap();
    assert!(shown.contains("Synthetic private script error") && !shown.contains("synthetic-value"), "{shown}");
    assert!(!recorded_generation(&harness).contains("Synthetic private script error"));
    assert_eq!(server.requests(), 0);
}

fn recorded_generation(harness: &Harness) -> String {
    with_store(harness.state(), |store| Ok(store.device_store()?.connection().query_row(
        "SELECT value FROM device_settings WHERE key='native-generation-journal-v1'", [], |row| row.get(0)).unwrap())).unwrap()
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
    assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()), ("sdk", Some("Synthetic private response")));
    let journal = recorded_generation(&harness);
    assert!(journal.contains("trigger-llm") && !journal.contains("Synthetic private response"));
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
        let harness = setup_character(&server.origin, json!({"useStreaming":true,"requestRetrys":1,"banCharacterset":[]}), None, card);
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
    let harness = setup_character(&server.origin, json!({"subModel":"gpt4o","openAIKey":"synthetic","cipherChat":true}), None, card.clone());
    assert!(matches!(harness.reservation().await, Reservation::Ticket { .. }));
    let harness = setup_character(&server.origin, json!({"subModel":"ollama-hosted"}), None, card.clone());
    assert!(matches!(harness.reservation_with_host(plugins).await, Reservation::Ticket { page_calls: true, .. }));
    // Only the main request runs an editRequest listener.
    let harness = setup_character(&server.origin, json!({"subModel":"ollama-hosted","modules":[listener],"enabledModules":["module"]}), None, card.clone());
    assert!(matches!(harness.reservation().await, Reservation::Ticket { .. }));
}

fn ask_name() -> Value {
    json!({"type":"v2GetAlertInput","display":"name?","displayType":"value","outputVar":"name","indent":0})
}

fn assert_rejected<T: std::fmt::Debug>(result: Result<T, crate::persistent_store::StoreError>, name: &str) {
    assert!(matches!(&result, Err(crate::persistent_store::StoreError::Validation { message })
        if *message == format!("native-generation:invalid:{name}")), "{result:?}");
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
        let mut request = harness.reserve_request();
        if let Some(host) = host { request["host"] = host; }
        let reservation = harness.reserve_request_value(request).await;
        match (reservation, expected) {
            (Ok(Reservation::Ticket { page_calls, .. }), Some(expected)) => assert_eq!(page_calls, expected),
            (reservation, None) => assert_rejected(reservation, "page-calls"),
            (reservation, expected) => panic!("expected {expected:?}: {reservation:?}"),
        }
    }

    // A script can build the name of a dialog, which only its run finds. Without the page the call raises in the script
    // and the send goes on.
    let server = serve("200 OK", &reply(json!("Synthetic reply.")), false).await;
    let card = start_trigger(json!([
        {"type":"v2SetVar","var":"before","value":"yes","valueType":"value","operator":"=","indent":0},
        {"type":"triggerlua","code":"onStart = async(function(id) _G['alert' .. 'Input'](id, 'name'):await() setChatVar(id, 'after', 'yes') end)"}
    ]));
    let harness = setup_character(&server.origin, json!({}), None, card);
    let reservation = harness.reservation_with_host(page_host(false)).await;
    let Reservation::Ticket { ticket, page_calls: false, .. } = reservation else { panic!("{reservation:?}"); };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{:?}", status.failure);
    let conversation = harness.conversation();
    assert_eq!((&conversation["scriptstate"]["$before"], conversation["scriptstate"].get("$after")), (&json!("yes"), None));
}

fn set_before(effect: Value) -> Value {
    json!([{"type":"v2SetVar","var":"before","value":"yes","valueType":"value","operator":"=","indent":0}, effect])
}

async fn assert_ended_by_name(harness: &Harness, ticket: &Ticket, name: &str) {
    let status = harness.settled(ticket).await;
    let failure = status.failure.unwrap();
    assert_eq!((status.phase, status.dispatch, failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref()),
        (Phase::Failed, RouteDispatch::None, "invalid", Some(name), Some("preparation")));
    assert_eq!(harness.conversation()["scriptstate"]["$before"], "yes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_trigger_model_call_that_fails_by_name_ends_the_send_and_keeps_the_earlier_changes() {
    // The reply holds a list where the server sends text.
    let server = serve("200 OK", &reply(json!(["Synthetic"])), false).await;
    let card = llm_trigger(set_before(
        json!({"type":"v2RunLLM","model":"model","value":"Hello","valueType":"value","outputVar":"answer","indent":0})));
    let harness = setup_character(&server.origin, json!({}), None, card);
    let ticket = harness.reserve().await;
    bounded(harness.execute(&ticket)).await;
    assert_ended_by_name(&harness, &ticket, "memory-output").await;
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_trigger_dialog_that_fails_by_name_ends_the_send_and_keeps_the_earlier_changes() {
    use super::host_port::HostExchange;
    let server = serve("200 OK", &reply(json!("Unused.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, start_trigger(set_before(ask_name())));
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let execute = spawn_execute(&harness, &ticket);
    let call = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("{call:?}"); };
    // An answer that does not say whether the dialog succeeded.
    lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"value":"Ada"}))).await;
    bounded(execute).await.unwrap().unwrap();
    assert_ended_by_name(&harness, &ticket, "page-call-result").await;
    assert_eq!(server.requests(), 0);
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

fn gemini_image_route(origin: &str, retries: u32, bans: &[&str], blank_fallback: bool) -> Harness {
    gemini_image_for_card(origin, retries, bans, blank_fallback, fixture())
}

fn gemini_image_for_card(origin: &str, retries: u32, bans: &[&str], blank_fallback: bool, mut seed: Value) -> Harness {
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
    if blank_fallback { root["ollamaURL"] = json!(origin); }
    let preset = &mut seed["preset"];
    preset["aiModel"] = json!("reverse_proxy");
    preset["customAPIFormat"] = json!(5);
    preset["customProxyRequestModel"] = json!("gemini-synthetic");
    preset["forceReplaceUrl"] = json!(format!("{origin}/gemini"));
    preset["proxyKey"] = json!("image-proxy-key");
    preset["outputImageModal"] = json!(true);
    if blank_fallback {
        preset["fallbackModels"] = json!({"model":["","ollama-hosted"]});
        preset["fallbackWhenBlankResponse"] = json!(true);
    }
    seed["conversation"]["message"] = seed["messages"].take();
    seed["character"]["chats"] = json!([seed["conversation"]]);
    let harness = setup_database(seed["root"].take(), seed["preset"].take(), seed["character"].take());
    manage_send_media(&harness);
    harness
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_ticket_rejects_new_image_output_before_dispatch() {
    let server = serve("200 OK", "{}", false).await;
    let harness = gemini_image_route(&server.origin, 0, &[], false);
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

fn gemini_png() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(3, 2).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gemini_image_deletion_fences_the_output_wait_and_final_commit() {
    use super::host_port::HostExchange;
    use base64::{engine::general_purpose::STANDARD, Engine};
    let png = gemini_png();
    let image = json!({"inlineData":{"mimeType":"image/png","data":STANDARD.encode(&png)}});
    let response = json!({"candidates":[{"content":{"parts":[image]}}]}).to_string();
    for point in ["before-wait", "before-final", "before-listener"] {
        let server = serve("200 OK", &response, false).await;
        let mut card = fixture();
        let listener = point == "before-listener";
        card["character"]["triggerscript"] = if listener {
            let code = r#"listenEdit("editOutput", function(id, value) setChat(id, 0, value) return value end)"#;
            json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}])
        } else {
            json!([{"type":"output","conditions":[],"effect":[
                {"type":"v2Wait","value":"0","valueType":"value","indent":0}, ask_name()
            ]}])
        };
        let harness = gemini_image_for_card(&server.origin, 1, &[], false, card);
        let mut saved = harness.messages();
        let mut host = page_host(true);
        host["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":1,"replacerBeforeRequest":0,
            "replacerAfterRequest":u32::from(listener),"chatOutput":0,"bodyIntercepters":0});
        let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("image output dialog refused") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
        let answer = |id, reply: Value| serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
        let execute = spawn_execute(&harness, &ticket);
        let published = exchange(None, None).await.unwrap();
        let HostExchange::Call { id, .. } = published else { panic!("expected publication: {published:?}") };
        assert_eq!(serde_json::to_value(&published).unwrap()["call"]["kind"], "inlayPublished");
        let marker = gallery_marker(&harness, &png);
        let edit = exchange(Some(id), Some(answer(id, json!({"ok":true})))).await.unwrap();
        let HostExchange::Call { id, .. } = edit else { panic!("{point}: expected image callback: {edit:?}") };
        let call = &serde_json::to_value(&edit).unwrap()["call"];
        assert_eq!(call["kind"], if listener { "replacerAfterRequest" } else { "script" });
        assert_eq!(call["text"], marker);
        let (held, reply, receipt) = if point != "before-final" {
            (id, json!({"ok":true}), None)
        } else {
            let dialog = exchange(Some(id), Some(answer(id, json!({"ok":true})))).await.unwrap();
            let HostExchange::Call { id, .. } = dialog else { panic!("expected output dialog: {dialog:?}") };
            assert_eq!(serde_json::to_value(&dialog).unwrap()["call"]["kind"], "dialog");
            let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
            assert_eq!(serde_json::to_value(&proof).unwrap()["receipts"]["output"]["sourceSequence"], "1");
            saved = harness.messages();
            assert_eq!(saved.last().unwrap()["data"], marker);
            (id, json!({"ok":true,"value":"Typed name"}), proof.receipts.output)
        };
        let key = marker.strip_prefix("{{inlayeddata::").unwrap().strip_suffix("}}").unwrap();
        with_store_mut(harness.state(), |store| store.delete_asset_alias("inlay", key, store.revision()?)).unwrap();
        let next = exchange(Some(held), Some(answer(held, reply))).await.unwrap();
        if listener {
            assert_eq!(harness.messages()[0], saved[0], "Lua stored a deleted image before the V3 output callback");
        }
        assert!(matches!(next, HostExchange::Closed), "{point}: deleted image must stop output: {next:?}");
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, server.requests()), (Phase::Failed, 1), "{point}");
        if listener {
            assert_eq!(status.failure.unwrap().field.as_deref(), Some("listener-commit"));
        }
        let proof = commands::proof(harness.handle(), ticket).await.unwrap();
        assert_eq!(proof.receipts.output, receipt, "deleted image advanced the output receipt");
        assert_eq!(harness.messages(), saved);
        assert!(harness.conversation()["scriptstate"].get("$name").is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gemini_image_replies_publish_before_usage_and_survive_stop() {
    use super::host_port::HostExchange;
    use base64::{engine::general_purpose::STANDARD, Engine};
    let png = gemini_png();
    let encoded = STANDARD.encode(&png);
    let image = json!({"inlineData":{"mimeType":"image/png","data":encoded}});
    let echo = "image-proxy-key image-auth-token image-header-key image-alias-key ordinary-trace";
    let shown = "[redacted] [redacted] [redacted] [redacted] ordinary-trace";
    for case in ["image", "mixed", "edit-only", "blank", "stop", "invalid"] {
        let parts = match case {
            "mixed" => json!([{"text":format!("Before {echo}")}, image, {"text":"After"}]),
            "invalid" => json!([image, {"inlineData":{"mimeType":"image/png","data":"invalid%%%base64"}}]),
            _ => json!([image]),
        };
        let reply = json!({"candidates":[{"content":{"parts":parts}}],"usageMetadata":{"totalTokenCount":12,"details":[{"message":echo}]}});
        // Stop at the first item's usage callback, before the second image can be published.
        let response = if case == "stop" { json!([reply, {"candidates":[{"content":{"parts":[image]}}]}]) } else { reply };
        let server = serve("200 OK", &response.to_string(), false).await;
        let blank = case == "blank";
        let harness = gemini_image_route(&server.origin, 1, &[], blank);
        let before = harness.messages();
        let observed = matches!(case, "mixed" | "stop" | "edit-only" | "blank");
        let ticket = if observed {
            let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
                "plugins":{"settled":true,"editProcess":0,"editOutput":u32::from(!blank),"replacerBeforeRequest":0,
                    "replacerAfterRequest":u32::from(blank),"chatOutput":0,"bodyIntercepters":u32::from(matches!(case, "mixed" | "stop"))}});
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
            let steps: &[&str] = match case {
                "edit-only" => &["publish", "output"],
                "blank" => &["publish", "after"],
                _ => &["request", "publish", "usage", "output"],
            };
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
                    "after" => {
                        assert_eq!(call["kind"], "replacerAfterRequest");
                        assert_eq!(call["text"], published.as_ref().unwrap().as_str());
                    }
                    _ => {
                        assert_eq!(call["mode"], "editoutput", "no repeat inlay acknowledgment before output");
                        let marker = published.as_ref().unwrap();
                        if case == "edit-only" { assert_eq!(call["text"], marker.as_str(), "edit-only image marker"); }
                        else { assert_eq!(call["text"], format!("Before {shown}\n\n{marker}\n\nAfter"), "image output credentials"); }
                    }
                }
                // A blank replacement cannot switch providers after the image was saved.
                let text = if step == "after" { r#"{"ok":true,"value":"   "}"# } else { r#"{"ok":true}"# };
                let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":text})).unwrap();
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
            "blank" => assert_eq!(harness.messages().last().unwrap()["data"], "", "blank replacement after publication"),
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
    let call = json!({"functionCall":{"id":"image_roll","name":"rollDice","args":{"notation":"1d1"}}});
    let overload = ("429 Too Many Requests", "RESOURCE_EXHAUSTED");
    let busy = ("503 Service Unavailable", "Busy");
    // A successful final reply exposes any retry after publication. Metadata alone still permits both retries.
    for (published, retries, errors) in [
        (true, 0, vec![]), (true, 0, vec![overload]), (true, 1, vec![busy]), (false, 1, vec![overload, busy]),
    ] {
        let parts = if published { json!([image, call]) } else { json!([{"text":"Rolling."}, call]) };
        let reply = |body: Value| respond("200 OK", &[], vec![serde_json::to_vec(&body).unwrap()], End::Finish);
        let server = serve_wire(|_, _| {
            let mut replies = vec![reply(json!({"candidates":[{"content":{"parts":parts}}],"usageMetadata":{"totalTokenCount":12}}))];
            for &(code, body) in &errors {
                replies.push(respond(code, &[], vec![body.as_bytes().to_vec()], End::Finish));
            }
            replies.push(reply(json!({"candidates":[{"content":{"parts":[{"text":"Done."}]}}]})));
            replies
        }).await;
        let harness = gemini_image_route(&server.origin, retries, &[], false);
        harness.app.manage(crate::native_mcp::tests::standard().as_ref().clone());
        with_store_mut(harness.state(), |store| store.commit(&crate::persistent_store::WorkingSetCommit {
            expected_revision: store.revision()?,
            root_mutations: Some([
                ("modules", json!([{"id":"dice","mcp":{"url":"internal:dice"}}])),
                ("enabledModules", json!(["dice"])),
                ("rememberToolUsage", json!(true)),
                ("simplifiedToolUse", json!(false)),
            ].into_iter().map(|(key, value)| crate::persistent_store::RootMutation::Set { key: key.into(), value }).collect()),
            ..Default::default()
        })).unwrap();
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        let requests = server.requests();
        assert_eq!(requests.len(), if published { 2 } else { 2 + errors.len() }, "image={published}, follow-up={errors:?}");
        assert_eq!(status.phase, Phase::Completed, "image and tool: {status:?}");
        let follow: Value = serde_json::from_slice(&requests[1].body).unwrap();
        let contents = follow["contents"].as_array().unwrap();
        let model = &contents[contents.len() - 2];
        assert_eq!(model["role"], "model");
        assert!(model["parts"].as_array().unwrap().ends_with(parts.as_array().unwrap()), "image and call replay");
        let rolled = "Rolled 1d1: 1 (Details: 1d1: [1] = 1)";
        assert_eq!(contents.last().unwrap()["parts"], json!([{"functionResponse":{"name":"rollDice","response":{"data":rolled}}}]));
        assert_eq!(harness.conversation()["toolCalls"]["image_roll"]["response"][0]["text"], rolled);
        let lead = if published { gallery_marker(&harness, &png) } else { "Rolling.".to_owned() };
        let mut expected = format!("{lead}\n\n<tool_call>image_roll\u{f100}rollDice</tool_call>");
        if published && !errors.is_empty() {
            assert_eq!(status.tool_alerts, ["Failed to fetch model response after tool execution"]);
        } else {
            assert!(status.tool_alerts.is_empty());
            expected.push_str("\n\n\n\nDone.");
        }
        assert_eq!(harness.messages().last().unwrap()["data"], expected);
    }

    // Latn matches the generated inlay marker itself. A text-only response on the same route can still retry.
    for (published, first) in [(true, image), (false, json!({"text":"blocked"}))] {
        let reply = |part: Value| {
            let body = json!({"candidates":[{"content":{"parts":[part]}}]});
            respond("200 OK", &[], vec![serde_json::to_vec(&body).unwrap()], End::Finish)
        };
        let server = serve_wire(|_, _| vec![reply(first), reply(json!({"text":"안녕"}))]).await;
        let harness = gemini_image_route(&server.origin, 1, &["Latn"], false);
        let before = harness.messages();
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        if published {
            assert_eq!(server.requests().len(), 1, "charset rejection replayed a published image");
            assert_eq!((status.phase, status.output), (Phase::Failed, RouteOutput::None));
            let failure = status.failure.unwrap();
            assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.sdk_message), ("banned", Some("Latn"), None));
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
    let harness = gemini_image_route(&server.origin, 0, &[], false);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_gemini_image_request_has_its_bodies_and_hides_its_keys() {
    use crate::native_generation::hypa_http_tests::isolate_loopback_test;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use risunest_network_log::{Query, Recorder, Replies, Settings, Side};

    if isolate_loopback_test(concat!(module_path!(), "::a_recorded_gemini_image_request_has_its_bodies_and_hides_its_keys")) { return; }
    let directory = tempfile::tempdir().unwrap();
    let recorder = Recorder::open(directory.path().join("recent"), directory.path().join("retained")).unwrap();
    recorder.configure(Settings { enabled: true, ..Default::default() }).unwrap();
    risunest_network_log::install(recorder.clone());
    let response = json!({"candidates":[{"content":{"parts":[
        {"inlineData":{"mimeType":"image/png","data":STANDARD.encode(gemini_png())}}
    ]}}]}).to_string();
    let server = serve("200 OK", &response, false).await;
    let harness = gemini_image_route(&server.origin, 0, &[], false);
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);

    let rows = recorder.list(Query { replies: Replies::All, ..Query::default() }).unwrap().items;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].url.starts_with(&format!("{}/gemini/models/gemini-synthetic:generateContent", server.origin)));
    let body = |side| recorder.snapshot(rows[0].id.clone()).unwrap().copy_body(side).unwrap();
    assert_eq!(body(Side::Request).as_bytes(), server.bodies()[0]);
    assert_eq!(body(Side::Response), response);
    let record = serde_json::to_string(&recorder.record(rows[0].id.clone()).unwrap()).unwrap();
    for key in ["image-proxy-key", "image-auth-token", "image-header-key", "image-alias-key"] {
        assert!(!record.contains(key), "{key} was recorded");
    }
    recorder.shutdown();
}

fn store_send_image(harness: &Harness, mime: &str) {
    manage_send_media(harness);
    with_store_mut(harness.state(), |store| {
        crate::external_storage::lww_tests::small_asset(store, "assets/pic.png", b"pic");
        Ok(())
    }).unwrap();
    store_image_alias(harness, "photo", mime);
}

fn store_image_alias(harness: &Harness, key: &str, mime: &str) {
    with_store_mut(harness.state(), |store| {
        let hash = crate::external_storage::lww_tests::small_asset(store, &format!("assets/{key}.png"), &[1, 2, 3]);
        store.commit_asset_alias(&crate::persistent_store::AssetAlias {
            key: key.into(), object_hash: Some(hash), kind: "inlay".into(), size: 3,
            mime: mime.into(), name: key.into(), ext: "png".into(),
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
async fn send_inlay_uses_the_current_module_order_after_catalog_edits() {
    use crate::persistent_store::{RootMutation, WorkingSetCommit};
    let server = serve("200 OK", r#"{"choices":[{"message":{"role":"assistant","content":"Seen."}}]}"#, false).await;
    let harness = inlay_route(&server.origin, "Look {{asset_prompt::shared}}", "image/png");
    let module = |id: &str, path: &str| {
        let mut assets = vec![json!(["Shared","assets/missing.png","png"]), json!(["shared",path,"png"]),
            json!(["shared","assets/missing.png","png"])];
        assets.extend((0..512).map(|i| json!([format!("scenery-{i}"), "assets/mountain.png", "png"])));
        json!({"id":id,"folderId":"places","namespace":"gallery","assets":assets})
    };
    let first = module("first", "assets/pic.png");
    let second = module("second", "assets/photo.png");
    let edit = |changes: Value| with_store_mut(harness.state(), |store| store.commit(&WorkingSetCommit {
        expected_revision: store.revision()?,
        root_mutations: Some(changes.as_object().unwrap().iter().map(|(key, value)| RootMutation::Set {
            key: key.clone(), value: value.clone(),
        }).collect()),
        ..Default::default()
    })).unwrap();
    edit(json!({"modules":[first,second], "enabledModules":["gallery"],
        "moduleFolders":[{"id":"places","name":"Places"}], "moduleDisplayOrder":["second","first"]}));
    for update in [None, Some(json!({"moduleDisplayOrder":["first","second"]}))] {
        if let Some(update) = update { edit(update); }
        let mut request = harness.reserve_request();
        request["kind"] = json!("body");
        request["host"] = page_host(true);
        request["operation"] = json!(uuid::Uuid::new_v4().to_string());
        let preview = commands::preview(harness.handle(), serde_json::from_value(request).unwrap()).await.unwrap();
        let value = serde_json::to_value(preview).unwrap();
        assert!(value["body"].to_string().contains("data:image/png;base64,cGlj"), "{value}");
    }
    edit(json!({"modules":[second,first]}));
    let reservation = harness.reservation_with_host(page_host(true)).await;
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    bounded(harness.execute(&ticket)).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    assert_eq!(server.requests(), 1);
    let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    let images: Vec<_> = body["messages"].as_array().unwrap().iter().flat_map(|row| row["content"].as_array().into_iter().flatten())
        .filter_map(|part| part["image_url"]["url"].as_str()).collect();
    assert_eq!(images, ["data:image/png;base64,AQID"]);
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
    caption_a_start_image(&["success", "failure", "cancel", "stop"]).await;
}

#[tokio::test]
async fn a_send_waits_for_a_caption_that_keeps_the_page_silent_until_the_page_is_replaced() {
    caption_a_start_image(&["silent", "silent-lost", "silent-stop"]).await;
}

async fn caption_a_start_image(modes: &[&str]) {
    use super::host_port::HostExchange;
    for &mode in modes {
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
                if mode.starts_with("silent") { silent_page().await; }
                if mode == "silent-lost" {
                    harness.state().reset_renderer_session().unwrap();
                    break;
                }
                if matches!(mode, "cancel" | "stop" | "silent-stop") {
                    let reason = if mode == "cancel" { CancelReason::Edit } else { CancelReason::User };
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
            "success" | "silent" => {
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
async fn output_checks_only_forwarded_start_images_after_gallery_deletion() {
    use super::host_port::HostExchange;
    for source in ["pic", "old", "stream-stop", "stream-eof", "stream-avatar", "stream-listener-stop", "stream-listener-eof"] {
        let listener = source.starts_with("stream-listener-");
        let stop = source.ends_with("-stop");
        let avatar = source == "stream-avatar" || listener;
        let marker = if avatar { "{{inlayed::photo}}" } else { "{{inlay::photo}}" };
        let streamed = source.starts_with("stream-");
        let server = if streamed {
            let first = format!("{}\n", json!({"message":{"role":"assistant","content":"Partial."},"done":false}));
            let last = format!("{}\n", reply(json!("")));
            loopback::serve_split("200 OK", &last, true, None, Some(first)).await
        } else {
            serve("200 OK", &reply(json!("Synthetic response.")), true).await
        };
        let mut card = fixture();
        card["root"]["ollamaURL"] = json!(server.origin);
        card["root"]["useStreaming"] = json!(streamed);
        card["conversation"]["message"] = card["messages"].clone();
        card["conversation"]["scriptstate"]["$old"] = json!("{{inlay::photo-old}}");
        card["character"]["chats"] = json!([card["conversation"]]);
        card["character"]["lowLevelAccess"] = json!(true);
        let output = if streamed {
            let code = if listener {
                r#"listenEdit("editOutput", function(id, text)
                    return text .. getCharacterImage(id) .. getChatVar(id, "old") .. " End."
                end)"#
            } else {
                r#"listenEdit("editOutput", function(id, text)
                    return text .. getChatVar(id, "pic") .. getChatVar(id, "old") .. " End."
                end)"#
            };
            json!({"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]})
        } else {
            json!({"type":"output","conditions":[],"effect":[
                {"type":"v2ModifyChat","index":"{{lastmessageid}}","indexType":"value","value":source,"valueType":"var","indent":0}
            ]})
        };
        card["character"]["triggerscript"] = json!([
            {"type":"start","conditions":[],"effect":[
                {"type":"v2ImgGen","value":"sky","valueType":"value","negValue":"clouds","negValueType":"value","outputVar":"pic","indent":0}
            ]},
            output
        ]);
        if avatar {
            card["character"]["lowLevelAccess"] = json!(false);
            if listener {
                card["character"]["triggerscript"] = json!([output]);
            } else {
                card["character"]["triggerscript"][0]["effect"] = json!([{"type":"triggerlua","code":
                    r#"onStart = async(function(id) setChatVar(id, "pic", getCharacterImage(id)) end)"#}]);
            }
        }
        let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
        let reservation = harness.reservation_with_host(page_host(true)).await;
        let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{source}: {reservation:?}") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
        let execute = spawn_execute(&harness, &ticket);
        let read = || commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000), None);
        // A pending stream read drives the listener that requests the avatar.
        let reading = if listener {
            server.requested(1).await;
            Some(tokio::spawn(read()))
        } else { None };
        let image = exchange(None, None, Some(25_000)).await.unwrap();
        let HostExchange::Call { id, .. } = image else { panic!("{source}: expected image: {image:?}") };
        if listener {
            assert_eq!(server.requests(), 1, "{source}");
            assert_eq!(json!(image)["call"], json!({"kind":"luaAvatar","avatar":"character","characterId":"character"}));
        } else if avatar {
            assert_eq!(json!(image)["call"], json!({"kind":"luaAvatar","avatar":"character","characterId":"character","preparing":true}));
        } else {
            assert_eq!(serde_json::to_value(&image).unwrap()["call"]["kind"], "image");
        }
        store_send_image(&harness, "image/png");
        let part = json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":marker}).to_string()});
        let answered = exchange(Some(id), Some(serde_json::from_value(part).unwrap()), None).await.unwrap();
        assert!(!matches!(answered, HostExchange::Call { .. }), "unexpected second call: {answered:?}");
        if !listener {
            server.requested(1).await;
            assert_eq!(harness.conversation()["scriptstate"]["$pic"], marker);
        }
        let before = harness.messages();
        if streamed {
            let update = match reading {
                Some(task) => task.await.unwrap().unwrap(),
                None => read().await.unwrap(),
            };
            assert_eq!(json!(update)["append"], format!("Partial.{marker}{{{{inlay::photo-old}}}} End."), "{source}");
            assert_eq!(harness.messages(), before);
        }
        with_store_mut(harness.state(), |store| store.delete_asset_alias("inlay", "photo", store.revision()?)).unwrap();
        if stop {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        } else {
            server.release();
        }
        let next = exchange(None, None, Some(25_000)).await.unwrap();
        assert!(matches!(next, HostExchange::Closed), "{source}: unexpected request after image: {next:?}");
        bounded(execute).await.unwrap().unwrap();
        let terminal = harness.settled(&ticket).await;
        assert_eq!(server.requests(), 1);
        if streamed {
            let expected = if stop { Phase::Cancelled } else { Phase::Failed };
            assert_eq!((terminal.phase, terminal.output), (expected, RouteOutput::Committed), "{source}");
            if stop {
                assert_eq!(terminal.cancel_decision, Some(CancelReason::User));
            } else {
                assert_eq!(terminal.failure.and_then(|failure| failure.stage).as_deref(), Some("offer"));
            }
            let rows = harness.messages();
            assert_eq!(rows.len(), before.len() + 1, "{source}");
            assert_eq!(&rows[..before.len()], before.as_slice(), "{source}");
            assert_eq!(rows.last().unwrap()["data"], "Partial.{{inlay::photo-old}} End.", "{source}");
        } else if source == "pic" {
            assert_eq!(terminal.phase, Phase::Failed);
            assert_eq!(harness.messages(), before);
        } else {
            assert_eq!(terminal.phase, Phase::Completed, "{:?}", terminal.failure);
            assert_eq!(harness.messages().last().unwrap()["data"], "{{inlay::photo-old}}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_avatar_alias_must_exist_when_start_or_output_edits_are_committed() {
    use super::host_port::HostExchange;
    for mode in ["output", "deleted-output", "deleted-start"] {
        let preparing = mode == "deleted-start";
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let code = if preparing {
            r#"onStart = async(function(id) setChat(id, 0, getPersonaImage(id)) end)"#
        } else {
            r#"onOutput = async(function(id) setChat(id, -1, getPersonaImageMain('unused'):await()) end)"#
        };
        let mut character = start_trigger(json!([{"type":"triggerlua","code":code}]));
        character["lowLevelAccess"] = json!(false);
        let harness = setup_character(&server.origin, json!({}), None, character);
        let reservation = harness.reservation_with_host(page_host(true)).await;
        let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let next = exchange(None, None).await.unwrap();
        let HostExchange::Call { id, .. } = next else { panic!("expected avatar: {next:?}") };
        let mut expected = json!({"kind":"luaAvatar","avatar":"persona","characterId":"character"});
        if preparing { expected["preparing"] = json!(true); }
        assert_eq!(json!(next)["call"], expected);
        let before = harness.conversation();
        store_image_alias(&harness, "persona.png", "image/png");
        let checkpoint = match mode {
            "deleted-output" => Some(delete_output_image(&harness, &ticket, "persona.png").await),
            "deleted-start" => {
                with_store_mut(harness.state(), |store| store.delete_asset_alias("inlay", "persona.png", store.revision()?)).unwrap();
                None
            }
            _ => None,
        };
        let part = json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true,"value":"{{inlayed::persona.png}}"}"#});
        assert!(matches!(exchange(Some(id), Some(serde_json::from_value(part).unwrap())).await.unwrap(), HostExchange::Closed));
        let executed = bounded(execute).await.unwrap();
        let status = harness.settled(&ticket).await;
        if preparing {
            // The rejected Start write ends the send before any request, as any other failed preparation write does.
            assert!(matches!(&executed, Err(error) if format!("{error:?}").contains("missing-inlay")), "{executed:?}");
            assert_eq!((status.phase, server.requests()), (Phase::Interrupted, 0));
            assert_eq!(harness.conversation(), before);
            continue;
        }
        assert_eq!(server.requests(), 1);
        if let Some((saved, receipt)) = checkpoint {
            assert_eq!((status.phase, status.output), (Phase::Failed, RouteOutput::Committed));
            assert_eq!(commands::proof(harness.handle(), ticket).await.unwrap().receipts.output, Some(receipt));
            assert_eq!(harness.conversation(), saved);
        } else {
            assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
            assert_eq!(harness.messages().last().unwrap()["data"], "{{inlayed::persona.png}}");
        }
    }
}

async fn delete_output_image(harness: &Harness, ticket: &Ticket, key: &str) -> (Value, commands::OutputReceiptProof) {
    let saved = harness.conversation();
    let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    let receipt = proof.receipts.output.expect("reply must be committed before the image wait");
    with_store_mut(harness.state(), |store| store.delete_asset_alias("inlay", key, store.revision()?)).unwrap();
    (saved, receipt)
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
    for source in ["declarative", "lua", "output", "deleted-output", "deleted-igp", "stop-output", "cancel", "stop-dsl-image", "stop-lua-image"] {
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let mut character = match source {
            "declarative" => start_trigger(json!([{"type":"v2ImgGen","value":"sky","valueType":"value","negValue":"clouds",
                "negValueType":"value","outputVar":"good","indent":0}])),
            "output" | "deleted-output" | "deleted-igp" | "stop-lua-image" => start_trigger(json!([{"type":"triggerlua","code":
                r#"onOutput = async(function(id)
                    local image = generateImage(id, 'sky', 'clouds', {orientation='portrait'}):await()
                    setChatVar(id, 'good', image)
                    setChat(id, -1, image)
                end)"#}])),
            "stop-dsl-image" => json!({"triggerscript":[{"type":"output","conditions":[],"effect":[
                {"type":"runImgGen","value":"sky","negValue":"clouds","inputVar":"good"},
                {"type":"runImgGen","value":"second","negValue":"","inputVar":"other"}
            ]}]}),
            "stop-output" => start_trigger(json!([{"type":"triggerlua","code":r#"onOutput = async(function(id)
                setDescription(id, 'Kept before confirmation.')
                if alertConfirm(id, 'Generate?'):await() then generateImage(id, 'sky', 'clouds'):await() end
            end)"#}])),
            _ => json!({"triggerscript": case["triggers"]}),
        };
        character["lowLevelAccess"] = json!(true);
        character["image"] = json!("assets/captured.png");
        let igp = source == "deleted-igp";
        let root = if igp { json!({"igpPrompt":"<|im_start|>user Draw","subModel":"ollama-hosted"}) } else { json!({}) };
        let harness = setup_character(&server.origin, root, None, character);
        let reservation = harness.reservation_with_host(page_host(true)).await;
        let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{source}: {reservation:?}"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
        let execute = spawn_execute(&harness, &ticket);
        let mut next = exchange(None, None, Some(25_000)).await.unwrap();
        if source == "stop-output" {
            let HostExchange::Call { id, .. } = next else { panic!("expected confirmation, got {next:?}"); };
            assert_eq!(serde_json::to_value(&next).unwrap()["call"]["type"], "confirm");
            lua_dialog_part(&harness, &ticket, &consumer, id, None).await;
            let description = || with_store(harness.state(), |store| store.read_character("character", None)).unwrap().unwrap().value["desc"].clone();
            assert_eq!(description(), "Kept before confirmation.");
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true,"value":true}))).await;
            next = exchange(None, None, Some(25_000)).await.unwrap();
            assert!(matches!(next, HostExchange::Closed), "Stop must prevent a new image request: {next:?}");
            let _ = bounded(execute).await.unwrap();
            let status = harness.settled(&ticket).await;
            assert_eq!((status.phase, status.cancel_decision, server.requests()), (Phase::Cancelled, Some(CancelReason::User), 1));
            assert_eq!(description(), "Kept before confirmation.");
            continue;
        }
        if matches!(source, "stop-dsl-image" | "stop-lua-image") {
            let HostExchange::Call { id, .. } = next else { panic!("{source}: expected image, got {next:?}"); };
            let checkpoint = harness.conversation();
            let issued = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            let seen = exchange(Some(id), None, Some(25_000)).await.unwrap();
            let released = matches!(seen, HostExchange::Cancelled { id: cancelled } if cancelled == id);
            let closed = released && matches!(exchange(None, None, Some(25_000)).await.unwrap(), HostExchange::Closed);
            // Release a stuck callback even when testing a broken Stop, without answering the image.
            if !closed { commands::cancel(harness.handle(), ticket.clone(), CancelReason::Edit).await.unwrap(); }
            let _ = bounded(execute).await.unwrap();
            let status = harness.settled(&ticket).await;
            assert_eq!(serde_json::to_value(&next).unwrap()["call"]["kind"], "image", "{source}");
            assert!(released, "{source}: Stop must cancel the held image: {seen:?}");
            assert!(closed, "{source}: unexpected request after Stop");
            assert_eq!((status.phase, status.cancel_decision, status.output, server.requests()),
                (Phase::Cancelled, Some(CancelReason::User), RouteOutput::Committed, 1), "{source}");
            let row = checkpoint["message"].as_array().unwrap().last().unwrap();
            assert_eq!(row["data"], "Synthetic response.", "{source}");
            assert_eq!(issued.output_message_id.as_deref(), row["chatId"].as_str(), "{source}");
            assert_eq!(commands::proof(harness.handle(), ticket).await.unwrap().receipts.output, issued.receipts.output, "{source}");
            assert_eq!(harness.conversation(), checkpoint, "{source}");
            continue;
        }
        let part = |id, reply: Value| serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
        let mut deleted = None;
        for (index, (call, answer)) in calls.iter().zip(answers).take(if source == "lua" { 2 } else { 1 }).enumerate() {
            let HostExchange::Call { id, .. } = next else { panic!("{source} {index}: expected image, got {next:?}"); };
            let mut want = json!({"kind":"image", "prompt":call[1], "negative":call[2], "v2":source == "declarative",
                "character":{"chaId":"character","image":"assets/captured.png"}});
            if source != "declarative" && !call[3].is_null() { want["orientation"] = call[3].clone(); }
            if matches!(source, "declarative" | "lua" | "cancel") { want["preparing"] = json!(true); }
            assert_eq!(serde_json::to_value(&next).unwrap()["call"], want, "{source} {index}");
            if source == "cancel" {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::Edit).await.unwrap();
                break;
            }
            let text = answer.as_str().map(|key| format!("{{{{inlay::{key}}}}}")).unwrap_or_else(|| "Error: Image generation failed".to_owned());
            if matches!(source, "output" | "deleted-output" | "deleted-igp") {
                store_image_alias(&harness, answer.as_str().unwrap(), "image/png");
            }
            let image = || part(id, json!({"ok":true,"value":text}));
            if igp {
                let primary = exchange(Some(id), Some(image()), Some(25_000)).await.unwrap();
                let HostExchange::Call { id, .. } = primary else { panic!("expected IGP primary, got {primary:?}") };
                assert_eq!(serde_json::to_value(&primary).unwrap()["call"]["kind"], "igpPrimary");
                server.release_except(1);
                exchange(Some(id), Some(part(id, json!({"ok":true}))), None).await.unwrap();
                server.requested(2).await;
            }
            if source == "deleted-output" || igp {
                let (saved, receipt) = delete_output_image(&harness, &ticket, answer.as_str().unwrap()).await;
                assert_eq!(saved["message"].as_array().unwrap().last().unwrap()["data"], if igp { text.as_str() } else { "Synthetic response." });
                deleted = Some((saved, receipt));
            }
            if igp {
                server.release();
            } else {
                next = exchange(Some(id), Some(image()), Some(25_000)).await.unwrap();
            }
        }
        let _ = bounded(execute).await.unwrap();
        let status = harness.settled(&ticket).await;
        if source == "cancel" {
            assert_eq!((status.phase, status.cancel_decision, server.requests()), (Phase::Cancelled, Some(CancelReason::Edit), 0));
        } else if let Some((saved, receipt)) = deleted {
            assert_eq!((status.phase, status.output, server.requests()), (Phase::Failed, RouteOutput::Committed, if igp { 2 } else { 1 }), "{source}");
            if igp { assert_eq!(status.failure.unwrap().field.as_deref(), Some("igp-append")); }
            assert_eq!(commands::proof(harness.handle(), ticket).await.unwrap().receipts.output, Some(receipt), "{source}");
            assert_eq!(harness.conversation(), saved, "{source}");
        } else {
            assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{source}");
            let stored = &harness.conversation()["scriptstate"];
            assert_eq!(stored["$good"], "{{inlay::lua-image}}", "{source}");
            if source == "output" { assert_eq!(harness.messages().last().unwrap()["data"], "{{inlay::lua-image}}"); }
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

async fn assert_lua_tokens(case: &Value, expected: &Value) {
    let server = serve("200 OK", &reply(json!("Answer.")), false).await;
    let mut card = fixture();
    card["root"]["ollamaURL"] = json!(server.origin);
    card["preset"]["aiModel"] = case["aiModel"].clone();
    card["preset"]["seperateModelsForAxModels"] = json!(true);
    card["preset"]["seperateModels"] = json!({"model":"ollama-hosted"});
    card["conversation"]["message"] = card["messages"].clone();
    card["character"]["chats"] = json!([card["conversation"]]);
    card["character"]["triggerscript"] = start_trigger(json!([{"type":"triggerlua","code":case["code"]}]))["triggerscript"].clone();
    card["character"]["lowLevelAccess"] = case["lowLevelAccess"].clone();
    let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
    let revision = harness.revision();
    let mut request = harness.reserve_request();
    request["kind"] = json!("prompt");
    let preview = bounded(commands::preview(harness.handle(), serde_json::from_value(request).unwrap())).await.unwrap();
    let value = serde_json::to_value(preview).unwrap();
    assert_eq!(value["prompt"].as_array().unwrap().last().unwrap()["content"], *expected);
    assert_eq!((server.requests(), harness.revision()), (0, revision));

    let ticket = harness.reserve().await;
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    assert_eq!(server.requests(), 1);
    let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    assert_eq!(body["messages"].as_array().unwrap().last().unwrap()["content"], *expected);
    assert_eq!(harness.conversation()["scriptstate"]["$result"], *expected);
    assert_eq!(harness.messages().last().unwrap()["data"], format!("Answer. {}", expected.as_str().unwrap()));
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
    for required in ["dialogs", "dropped", "denied", "tokens"] {
        assert!(cases.iter().any(|case| case["id"] == required));
    }
    for (case, row) in cases.iter().zip(recorded) {
        assert_eq!(row["id"], case["id"]);
        if case["id"] == "similarity" { continue; } // Replayed with MiniLM in trigger_similarity.
        let label = &case["id"];
        let result = &row["result"];
        assert_eq!(result["errors"], 0, "{label}");
        if label == "tokens" {
            assert_lua_tokens(case, &result["result"]).await;
            continue;
        }
        let mut character = start_trigger(json!([{"type":"triggerlua","code":case["code"]}]));
        character["lowLevelAccess"] = case["lowLevelAccess"].clone();
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let harness = setup_character(&server.origin, json!({}), None, character);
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
    for windowed in [false, true] {
        for answer in [false, true] { assert_output_dialog(windowed, OutputConfirmation::Answer(answer)).await; }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_lua_output_confirmation_discards_the_answer_and_following_notice() {
    for windowed in [false, true] {
        assert_output_dialog(windowed, OutputConfirmation::StopThenConfirm).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_lua_edit_output_keeps_what_the_listener_writes_and_skips_the_following_question() {
    for windowed in [false, true] {
        assert_output_dialog(windowed, OutputConfirmation::StopDuringEdit).await;
    }
}

fn dialog_messages(windowed: bool) -> Option<Value> {
    windowed.then(|| {
        let mut messages = fixture()["messages"].clone();
        messages[1]["disabled"] = json!("allBefore");
        messages
    })
}

async fn reserve_dialog(harness: &Harness, windowed: bool) -> Reservation {
    let mut request = harness.reserve_request();
    request["host"] = page_host(true);
    if windowed { request["historyWindow"] = json!({"multiplier":1.0}); }
    harness.reserve_request_value(request).await.unwrap()
}

fn assert_pre_wait_variables(state: &Value, source: &str) {
    assert_eq!(state["$prior"], "Synthetic response.", "{source}: variable before Stop");
}

fn assert_reopened_conversation(harness: Harness, saved: Value) {
    assert_reopened_output(harness, saved, None);
}

fn assert_reopened_output(harness: Harness, saved: Value, description: Option<&str>) {
    let Harness { app, _directory } = harness;
    drop(app);
    let store = PersistentStore::open(_directory.path()).unwrap();
    assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value, saved);
    if let Some(description) = description {
        assert_eq!(store.read_character("character", None).unwrap().unwrap().value["desc"], description);
    }
}

enum OutputConfirmation { Answer(bool), StopThenConfirm, StopDuringEdit }

async fn assert_output_dialog(windowed: bool, confirmation: OutputConfirmation) {
    use super::host_port::HostExchange;
    let card = r#"
        listenEdit("editOutput", function(id, text)
            setDescription(id, "Before reply.")
            setChatVar(id, "listened", "before reply")
            upsertLocalLoreBook(id, "entry", "Listener lore.", {})
            local edit = alertInput(id, "reply"):await()
            setDescription(id, text .. edit)
            return text .. edit
        end)
    "#;
    let code = r#"
        listenEdit("editRequest", function(id, messages)
            messages[#messages].content = alertInput(id, "request"):await()
            return messages
        end)
        listenEdit("editOutput", function(id, text)
            return text .. alertInput(id, "suffix"):await()
        end)
        onOutput = async(function(id)
            setChatVar(id, "prior", "Synthetic response.")
            local confirmed = alertConfirm(id, "keep?"):await()
            setChatVar(id, "confirmed", tostring(confirmed))
            if confirmed then alertNormal(id, "answered") end
        end)
    "#;
    let root = json!({"enabledModules":["dialogs"],"modules":[{"id":"dialogs","name":"Synthetic dialogs",
        "trigger":[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}]});
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let character = json!({"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":card}]}]});
    let harness = setup_character(&server.origin, root, dialog_messages(windowed), character);
    let before = harness.messages();
    let edited_reply_id = || {
        let rows = harness.messages();
        assert_eq!(rows.len(), before.len() + 1);
        assert_eq!(&rows[..before.len()], before.as_slice());
        let row = rows.last().unwrap();
        assert_eq!(row["data"], "Synthetic response. Edited.");
        row["chatId"].as_str().unwrap().to_owned()
    };
    let (stop_at, answer) = match confirmation {
        OutputConfirmation::Answer(value) => (None, value),
        OutputConfirmation::StopThenConfirm => (Some("keep?"), true),
        OutputConfirmation::StopDuringEdit => (Some("reply"), true),
    };
    let stop = stop_at.is_some();
    let mut checkpoint = None;
    let mut listener_waits = Vec::new();
    let reservation = reserve_dialog(&harness, windowed).await;
    let Reservation::Ticket { ticket, page_calls: true, .. } = reservation else { panic!("{reservation:?}"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let receive = || commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000));
    let execute = spawn_execute(&harness, &ticket);
    let mut next = receive().await.unwrap();
    for (kind, message, value, sent) in [("input", "request", json!("Edited request."), 0),
        ("input", "reply", json!(" Edited"), 1), ("input", "suffix", json!("."), 1),
        ("confirm", "keep?", json!(answer), 1)] {
        let HostExchange::Call { id, .. } = next else { panic!("expected {message}, got {next:?}"); };
        assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"dialog","type":kind,"msg":message,"deferred":true}));
        assert_eq!(server.requests(), sent, "{message}");
        lua_dialog_part(&harness, &ticket, &consumer, id, None).await;
        if matches!(message, "reply" | "suffix") {
            let issued = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
            assert!(issued.output_message_id.is_none() && issued.receipts.output.is_none());
            assert_eq!(harness.messages(), before, "editOutput has not returned");
            let character = with_store(harness.state(), |store| store.read_character("character", None)).unwrap().unwrap().value;
            listener_waits.push((message, character["desc"].clone(), issued));
        }
        if kind == "confirm" {
            let issued = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
            assert_eq!(issued.output_message_id, Some(edited_reply_id()));
            assert_eq!(serde_json::to_value(&issued).unwrap()["receipts"]["output"]["sourceSequence"], "1");
            let pending = harness.conversation();
            assert_pre_wait_variables(&pending["scriptstate"], "Lua");
            assert!(pending["scriptstate"].get("$confirmed").is_none());
            checkpoint = Some(issued);
        }
        if stop_at == Some(message) {
            let status = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!(status.cancel_decision, Some(CancelReason::User));
            // A split answer proves that the original question is still accepting input after Stop.
            let send = |index: u64, last: bool, text: &str| {
                let part = json!({"id":id,"index":index,"last":last,"text":text});
                commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id),
                    Some(serde_json::from_value(part).unwrap()), None)
            };
            let held = send(0, false, r#"{"ok":true,"value":"#).await.unwrap();
            assert!(matches!(held, HostExchange::More), "Stop leaves {message} open: {held:?}");
            let accepted = send(1, true, &format!("{value}}}")).await.unwrap();
            assert!(matches!(accepted, HostExchange::Idle), "{message}: {accepted:?}");
            next = receive().await.unwrap();
            // Release any unexpected second question before joining the owner on a regression.
            if !matches!(next, HostExchange::Closed) {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::Edit).await.unwrap();
            }
            break;
        }
        lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true,"value":value}))).await;
        next = receive().await.unwrap();
    }
    if !stop && answer {
        let HostExchange::Call { id, .. } = next else { panic!("expected the confirmation notice: {next:?}"); };
        assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"dialog","type":"normal","msg":"answered"}));
        lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true}))).await;
        next = receive().await.unwrap();
    }
    let _ = bounded(execute).await.unwrap();
    assert!(matches!(next, HostExchange::Closed), "unexpected call after output dialog (stop_at={stop_at:?}): {next:?}");
    let status = harness.settled(&ticket).await;
    let proof = commands::proof(harness.handle(), ticket).await.unwrap();
    for (message, description, issued) in &listener_waits {
        assert_eq!(description, if *message == "reply" { "Before reply." } else { "Synthetic response. Edited" });
        assert!(issued.affected_unit_keys.iter().any(|key| key == r#"["character","character","desc"]"#));
    }
    let (_, _, last_wait) = listener_waits.last().unwrap();
    let receipt = last_wait.receipts.effects.iter().find(|receipt| receipt["receiptRevision"] == last_wait.revision)
        .expect("missing description receipt");
    assert!(proof.receipts.effects.contains(receipt), "listener write was replayed");
    let saved = harness.conversation();
    if stop_at == Some("reply") {
        assert_eq!((status.phase, status.cancel_decision, status.output, server.requests()),
            (Phase::Cancelled, Some(CancelReason::User), RouteOutput::None, 1));
        assert_eq!(harness.messages(), before);
        assert!(proof.output_message_id.is_none() && proof.receipts.output.is_none());
        assert_eq!(saved["localLore"][0]["content"], "Listener lore.");
        assert_eq!(saved["scriptstate"]["$listened"], "before reply");
        assert_reopened_output(harness, saved, Some("Synthetic response. Edited"));
        return;
    }
    let phase = if stop { Phase::Cancelled } else { Phase::Completed };
    assert_eq!((status.phase, status.output, server.requests()), (phase, RouteOutput::Committed, 1));
    let issued = checkpoint.unwrap();
    assert_eq!(proof.output_message_id, issued.output_message_id);
    assert_eq!(proof.output_message_id, Some(edited_reply_id()));
    let request: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
    assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "Edited request.");
    assert_eq!(saved["localLore"][0]["content"], "Listener lore.");
    if stop {
        assert_pre_wait_variables(&saved["scriptstate"], "Lua");
        assert!(saved["scriptstate"].get("$confirmed").is_none());
        assert_eq!(proof.receipts.output, issued.receipts.output);
    } else {
        assert_eq!(serde_json::to_value(&proof).unwrap()["receipts"]["output"]["sourceSequence"], "2");
        assert_eq!(saved["scriptstate"]["$prior"], "Synthetic response.");
        assert_eq!(saved["scriptstate"]["$confirmed"], answer.to_string());
    }
    assert_reopened_output(harness, saved, Some("Synthetic response. Edited"));
}

// A start trigger's dialog crosses the host port while the send prepares, after its wait, and the answer is stored as TS
// stores it. A user Stop leaves the dialog waiting and the send ends Cancelled after the answer; a hard stop, or a new
// document that loses the dialog, ends the send at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trigger_dialogs_cross_the_host_port_while_the_send_prepares() {
    for outcome in ["answered", "stop", "edit", "lost"] {
        assert_dialog_outcome(outcome, DialogTrigger::Start).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_dialogs_wait_after_stop_and_cancel_on_edit_or_document_loss() {
    for outcome in ["stop", "edit", "lost", "reset-before-open", "reset"] {
        assert_dialog_outcome(outcome, DialogTrigger::Lua).await;
    }
}

fn submit_module_input(origin: &str, root: Value, text: &str) -> Harness {
    use crate::native_script::input::{input_in, InputReply};
    use risunest_ir::{clock::Fixed, rng::Tape};
    use std::sync::{atomic::AtomicBool, Arc};
    let mut messages = fixture()["messages"].clone();
    messages.as_array_mut().unwrap().truncate(2);
    let harness = setup(origin, root, Some(messages));
    let mut input = harness.reserve_request();
    input.as_object_mut().unwrap().remove("intent");
    input["requestId"] = json!(uuid::Uuid::new_v4().to_string());
    input["text"] = json!(text);
    input["host"] = page_host(false);
    input["host"]["plugins"] = json!({"settled":true,"editInput":0});
    let request = serde_json::from_value(input).unwrap();
    let committed = with_store_mut(harness.state(), |store| input_in(store, &request, Tape::new(vec![0.25; 64]),
        Arc::new(Fixed(1_765_000_000_123.0)), &mut || uuid::Uuid::new_v4().to_string(), Arc::new(AtomicBool::new(false)))).unwrap();
    assert!(matches!(committed, InputReply::Committed { .. }), "{committed:?}");
    harness
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_module_input_runs_once_before_send_and_does_not_repeat_on_continue() {
    let server = serve("200 OK", &reply(json!("Answer.")), false).await;
    let root = json!({"useStreaming":false,"enabledModules":["counter"],"modules":[{"id":"counter","trigger":[
        {"type":"input","comment":"count","conditions":[],"effect":[{"type":"setvar","var":"visits","value":"1","operator":"+="}]}
    ]}]});
    let harness = submit_module_input(&server.origin, root, "Question {{getvar::visits}}.");
    let submitted = harness.messages();
    assert_eq!(submitted[2]["data"], "Question 1.");
    assert_eq!(harness.conversation()["scriptstate"]["$visits"], "1");

    for (index, (kind, answer)) in [("ordinary", "Answer."), ("continue", "Answer.Answer.")].into_iter().enumerate() {
        let mut request = harness.reserve_request();
        request["intent"] = json!({"kind":kind});
        request["host"] = page_host(false);
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{kind}: {reservation:?}"); };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, server.requests()), (Phase::Completed, index + 1), "{kind}: {:?}", status.failure);
        let body: Value = serde_json::from_slice(&server.bodies()[index]).unwrap();
        let sent = body["messages"].as_array().unwrap();
        assert_eq!(sent.iter().rfind(|row| row["role"] == "user").unwrap()["content"], "Question 1.", "{kind}");
        let saved = harness.conversation();
        let rows = saved["message"].as_array().unwrap();
        assert_eq!(rows.len(), 4, "{kind}");
        assert_eq!(&rows[..3], submitted.as_slice(), "{kind}");
        assert_eq!(rows[3]["data"], answer, "{kind}");
        assert_eq!(saved["scriptstate"]["$visits"], "1", "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_module_lua_edits_the_submitted_input_and_terminal_reply_once() {
    let code = r#"
        function onInput(id)
            setChatVar(id, "visits", tostring((tonumber(getChatVar(id, "visits")) or 0) + 1))
        end
        listenEdit("editInput", function(id, value) return value .. " [input]" end)
        listenEdit("editRequest", function(id, messages)
            messages[#messages].content = messages[#messages].content .. " [request]"
            return messages
        end)
        function onOutput(id)
            local tail = getChatLength(id) - 1
            setChat(id, tail, getChatData(id, tail) .. " [output " .. getChatVar(id, "visits") .. "]")
        end
    "#;
    for streaming in [false, true] {
        let server = serve("200 OK", &(reply(json!("Answer.")) + "\n"), false).await;
        let root = json!({"useStreaming":streaming,"enabledModules":["edits"],"modules":[{"id":"edits","trigger":[
            {"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}
        ]}]});
        let harness = submit_module_input(&server.origin, root, "Question.");
        let submitted = harness.messages();
        assert_eq!(submitted.len(), 3);
        assert_eq!(submitted[2]["data"], "Question. [input]");
        assert_eq!(harness.conversation()["scriptstate"]["$visits"], "1");

        let reservation = harness.reservation_with_host(page_host(false)).await;
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}"); };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "streaming={streaming}");
        let body: Value = serde_json::from_slice(&server.bodies()[0]).unwrap();
        assert_eq!(body["stream"], streaming);
        let sent = body["messages"].as_array().unwrap();
        assert_eq!(sent.iter().rfind(|row| row["role"] == "user").unwrap()["content"], "Question. [input]");
        assert_eq!(sent.last().unwrap()["content"], "Synthetic author note. [request]");
        let saved = harness.conversation();
        let rows = saved["message"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(&rows[..3], submitted.as_slice());
        assert_eq!(rows[3]["data"], "Answer. [output 1]");
        assert_eq!(saved["scriptstate"]["$visits"], "1");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_output_runs_card_then_selected_modules_in_stored_order_with_their_own_permissions() {
    let server = serve("200 OK", &reply(json!("Answer.")), false).await;
    let append = |suffix: &str| json!({"type":"v2ConcatString","source1":"order","source1Type":"var",
        "source2":suffix,"source2Type":"value","outputVar":"order","indent":0});
    let character = json!({"lowLevelAccess":true,"triggerscript":[{"type":"output","conditions":[],"effect":[append("/card")]}]});
    let root = json!({"enabledModules":["last","lua","first"],"modules":[
        {"id":"first","trigger":[
            {"type":"start","conditions":[],"effect":[
                {"type":"v2SetVar","var":"order","value":"{{#if 1}}start{{/if}}","valueType":"value","operator":"=","indent":0}
            ]},
            {"type":"output","conditions":[],"effect":[append("/first")]}
        ]},
        {"id":"inactive","trigger":[{"type":"output","conditions":[],"effect":[ask_name()]}]},
        {"id":"lua","trigger":[{"type":"manual","comment":"","conditions":[],"effect":[
            {"type":"triggerlua","code":"function onOutput(id) setChatVar(id, 'order', getChatVar(id, 'order') .. '/lua') end"}
        ]}]},
        {"id":"last","lowLevelAccess":false,"trigger":[{"type":"output","conditions":[],"effect":[
            {"type":"runImgGen","value":"unprivileged","negValue":"","inputVar":"image"}, append("/last"),
            {"type":"v2ModifyChat","index":"{{lastmessageid}}","indexType":"value","value":"order","valueType":"var","indent":0}
        ]}]}
    ]});
    let harness = setup_character(&server.origin, root, None, character);
    let reservation = harness.reservation_with_host(page_host(false)).await;
    let Reservation::Ticket { ticket, page_calls: false, .. } = reservation else { panic!("{reservation:?}"); };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{:?}", status.failure);
    let saved = harness.conversation();
    let expected = "start/card/first/lua/last";
    assert_eq!(saved["scriptstate"]["$order"], expected);
    assert!(saved["scriptstate"].get("$image").is_none());
    assert_eq!(harness.messages().last().unwrap()["data"], expected);
    assert_reopened_conversation(harness, saved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_module_declarative_output_runs_at_stream_end_and_on_buffered_continue() {
    let server = serve("200 OK", &reply(json!(" answer.")), false).await;
    let mut root = json!({"useStreaming":false,"enabledModules":["selected"],"modules":[{"id":"selected","trigger":[
        {"type":"output","conditions":[],"effect":[{"type":"v2GetLastMessage","outputVar":"prior","indent":0}]}
    ]}]});
    let harness = setup(&server.origin, root.clone(), Some(json!([{"role":"char","data":"Partial.","chatId":"tail"}])));
    let mut request = harness.reserve_request();
    request["intent"] = json!({"kind":"continue"});
    let reservation = harness.reserve_request_value(request).await.unwrap();
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}"); };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{:?}", status.failure);
    let saved = harness.conversation();
    assert_eq!(saved["scriptstate"]["$prior"], "Partial. answer.");
    assert_eq!(saved["message"][0]["data"], saved["scriptstate"]["$prior"]);
    assert_reopened_conversation(harness, saved);

    let first = format!("{}\n", json!({"message":{"role":"assistant","content":"First"},"done":false}));
    let last = format!("{}\n", reply(json!(" answer.")));
    let server = loopback::serve_split("200 OK", &last, true, None, Some(first)).await;
    root["useStreaming"] = json!(true);
    let harness = setup(&server.origin, root, None);
    let reservation = harness.reservation().await;
    let Reservation::Ticket { ticket, page_calls: false, .. } = reservation else { panic!("{reservation:?}"); };
    bounded(harness.execute(&ticket)).await;
    server.requested(1).await;
    let update = commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000), None).await.unwrap();
    assert_eq!(json!(update)["append"], "First");
    assert!(harness.conversation()["scriptstate"].get("$prior").is_none());
    server.release();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    assert_eq!(harness.execute(&ticket).await.phase, Phase::Completed);
    assert_eq!(server.requests(), 1);
    assert_eq!(harness.conversation()["scriptstate"]["$prior"], "First answer.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_output_wait_resumes_without_a_page() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let character = json!({"triggerscript":[{"type":"output","conditions":[],"effect":[
        {"type":"v2Wait","value":"0","valueType":"value","indent":0},
        {"type":"modifychat","index":"{{lastmessageid}}","value":"After waiting."}
    ]}]});
    let harness = setup_character(&server.origin, json!({}), None, character);
    let Reservation::Ticket { ticket, page_calls: false, .. } = harness.reservation().await
        else { panic!("an output timer does not need the page"); };
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, server.requests()), (Phase::Completed, 1), "{:?}", status.failure);
    assert_eq!(harness.messages().last().unwrap()["data"], "After waiting.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_output_dialog_drives_images_or_keeps_the_checkpoint_on_cancellation() {
    for outcome in ["answered", "image-failed", "image-deleted", "stop", "lost", "edit"] {
        assert_dialog_outcome(outcome, DialogTrigger::Output { windowed: false }).await;
    }
    for outcome in ["answered", "image-failed", "stop"] {
        assert_dialog_outcome(outcome, DialogTrigger::Output { windowed: true }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_module_output_alone_requests_the_page_and_keeps_its_checkpoint_on_stop_or_loss() {
    for outcome in ["answered", "stop", "lost"] {
        assert_dialog_outcome(outcome, DialogTrigger::ModuleOutput).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_module_start_finishes_after_stop_without_dispatch() {
    for outcome in ["answered", "stop"] {
        assert_dialog_outcome(outcome, DialogTrigger::StreamStart).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_card_then_module_output_keeps_pre_wait_writes_and_finalizes_once() {
    for (outcome, windowed) in [("answered", false), ("stop", false), ("stop", true), ("lost", false)] {
        assert_dialog_outcome(outcome, DialogTrigger::StreamOutput { windowed }).await;
    }
}

enum DialogTrigger { Start, Lua, Output { windowed: bool }, ModuleOutput, StreamStart, StreamOutput { windowed: bool } }

async fn assert_dialog_outcome(outcome: &str, trigger: DialogTrigger) {
    use super::host_port::HostExchange;
    let streaming = matches!(trigger, DialogTrigger::StreamStart | DialogTrigger::StreamOutput { .. });
    let server = serve("200 OK", &(reply(json!("Synthetic response.")) + "\n"), false).await;
    let pause = json!({"type":"v2Wait","value":"0","valueType":"value","indent":0});
    let lua = matches!(trigger, DialogTrigger::Lua);
    let module = streaming || matches!(trigger, DialogTrigger::ModuleOutput);
    let output = matches!(trigger, DialogTrigger::ModuleOutput | DialogTrigger::Output { .. } | DialogTrigger::StreamOutput { .. });
    let windowed = matches!(trigger, DialogTrigger::Output { windowed: true } | DialogTrigger::StreamOutput { windowed: true });
    let mut character = match trigger {
        DialogTrigger::Start => start_trigger(json!([pause, ask_name()])),
        DialogTrigger::StreamStart => start_trigger(json!([pause, ask_name(),
            {"type":"v2ConcatString","source1":"name","source1Type":"var","source2":"/started","source2Type":"value","outputVar":"trace","indent":0}
        ])),
        DialogTrigger::Lua => start_trigger(json!([{"type":"triggerlua","code":r#"onStart = async(function(id)
            setChatVar(id, "name", "pending")
            local name = alertInput(id, "name?"):await()
            setChatVar(id, "name", name)
        end)"#}])),
        DialogTrigger::Output { .. } | DialogTrigger::ModuleOutput | DialogTrigger::StreamOutput { .. } => json!({"lowLevelAccess":true,"image":"assets/captured.png","triggerscript":[
            {"type":"output","conditions":[],"effect":[
                {"type":"v2GetLastMessage","outputVar":"prior","indent":0},
                {"type":"modifychat","index":"{{lastmessageid}}","value":"Pending edit."}, pause, ask_name(),
                {"type":"runImgGen","value":"draw {{getvar::name}}","negValue":"clouds","inputVar":"legacy"},
                {"type":"v2ImgGen","value":"name","valueType":"var","negValue":"prior","negValueType":"var","outputVar":"pic","indent":0},
                {"type":"v2ModifyChat","index":"{{lastmessageid}}","indexType":"value","value":"pic","valueType":"var","indent":0}
            ]}
        ]}),
    };
    let mut root = json!({});
    if module {
        let mut triggers = character.as_object_mut().unwrap().remove("triggerscript").unwrap();
        if streaming && output {
            character["triggerscript"] = json!([{"type":"output","conditions":[],"effect":[
                {"type":"v2GetLastMessage","outputVar":"prior","indent":0}, pause
            ]}]);
            triggers[0]["effect"][0] = json!({"type":"v2ConcatString","source1":"prior","source1Type":"var",
                "source2":"/module","source2Type":"value","outputVar":"trace","indent":0});
        }
        character["lowLevelAccess"] = json!(false);
        root = json!({"useStreaming":streaming,"enabledModules":["dialog"],"modules":[{"id":"dialog","lowLevelAccess":true,"trigger":triggers}]});
    }
    let harness = setup_character(&server.origin, root, dialog_messages(windowed), character);
    if module {
        let mut request = harness.reserve_request();
        request["host"] = page_host(false);
        assert_rejected(harness.reserve_request_value(request).await, "page-calls");
        assert!(harness.active().await.is_empty());
    }
    let before = harness.messages();
    let Reservation::Ticket { ticket, page_calls: true, .. } = reserve_dialog(&harness, windowed).await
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
        assert_eq!(harness.conversation()["scriptstate"]["$name"], "pending", "a script stores its variables before it waits");
    }
    assert_eq!(server.requests(), usize::from(output), "{outcome}");
    if streaming {
        let duplicate = bounded(harness.execute(&ticket)).await;
        let dispatch = if output { RouteDispatch::Issued } else { RouteDispatch::None };
        assert_eq!((duplicate.phase, duplicate.dispatch), (Phase::Running, dispatch), "{outcome}");
    }
    let checkpoint = if output {
        let issued = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        let rows = harness.messages();
        assert_eq!(rows.len(), before.len() + 1, "{outcome}");
        assert_eq!(&rows[..before.len()], before.as_slice());
        let reply = rows.last().unwrap();
        assert_eq!(reply["data"], "Synthetic response.");
        assert_eq!(issued.output_message_id.as_deref(), reply["chatId"].as_str());
        assert_eq!(serde_json::to_value(&issued).unwrap()["receipts"]["output"]["sourceSequence"], "1");
        let pending = harness.conversation();
        assert_pre_wait_variables(&pending["scriptstate"], outcome);
        if streaming { assert_eq!(pending["scriptstate"]["$trace"], "Synthetic response./module", "{outcome}"); }
        assert!(pending["scriptstate"].get("$name").is_none(), "{outcome}");
        Some((issued, rows))
    } else { None };
    let answer = || serde_json::from_value(json!({ "id": id, "index": 0, "last": true, "text": r#"{"ok":true,"value":"Typed name"}"# })).unwrap();
    let mut deleted = None;
    match outcome {
        "answered" | "image-failed" | "image-deleted" if output => {
            let mut next = exchange(Some(id), Some(answer()), Some(25_000)).await.unwrap();
            for (v2, prompt, negative, value) in [
                (false, "draw Typed name", "clouds", "Error: Image generation failed"),
                (true, "Typed name", "Synthetic response.", "{{inlay::photo}}"),
            ] {
                let HostExchange::Call { id, .. } = next else { panic!("expected image for {prompt}: {next:?}"); };
                assert_eq!(serde_json::to_value(&next).unwrap()["call"], json!({"kind":"image","v2":v2,
                    "prompt":prompt,"negative":negative,"character":{"chaId":"character","image":"assets/captured.png"}}));
                let reply = if v2 && outcome == "image-failed" {
                    json!({"ok":false,"message":"Synthetic private inlay write error"})
                } else {
                    if v2 { store_send_image(&harness, "image/png"); }
                    if v2 && outcome == "image-deleted" {
                        deleted = Some(delete_output_image(&harness, &ticket, "photo").await);
                    }
                    json!({"ok":true,"value":value})
                };
                let part = json!({"id":id,"index":0,"last":true,"text":reply.to_string()});
                next = exchange(Some(id), Some(serde_json::from_value(part).unwrap()), Some(25_000)).await.unwrap();
            }
            assert!(matches!(next, HostExchange::Closed), "unexpected extra request: {next:?}");
        }
        "answered" => { exchange(Some(id), Some(answer()), None).await.unwrap(); }
        "stop" => {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            let held = exchange(Some(id), None, Some(500)).await.unwrap();
            assert!(matches!(held, HostExchange::Idle), "Stop leaves the dialog open: {held:?}");
            if lua { lua_dialog_part(&harness, &ticket, &consumer, id, Some(json!({"ok":true,"value":"Typed name"}))).await; }
            else if output {
                let next = exchange(Some(id), Some(answer()), Some(25_000)).await.unwrap();
                assert!(matches!(next, HostExchange::Closed), "Stop must prevent a new image request: {next:?}");
            } else { exchange(Some(id), Some(answer()), None).await.unwrap(); }
        }
        "edit" => { commands::cancel(harness.handle(), ticket.clone(), CancelReason::Edit).await.unwrap(); }
        "lost" => {
            let replacement = uuid::Uuid::new_v4().to_string();
            let next = commands::host_exchange(harness.handle(), ticket.clone(), replacement, output, None, None,
                output.then_some(25_000)).await.unwrap();
            if output { assert!(matches!(next, HostExchange::Closed), "page loss must end the trigger: {next:?}"); }
        }
        "reset-before-open" | "reset" => harness.state().reset_renderer_session().unwrap(),
        _ => unreachable!(),
    }
    let _ = bounded(execute).await.unwrap();
    let status = harness.settled(&ticket).await;
    let saved = harness.conversation();
    let name = saved["scriptstate"]["$name"].clone();
    if streaming {
        assert_eq!(saved["scriptstate"]["$trace"], if output { "Synthetic response./module" } else { "Typed name/started" }, "{outcome}");
        if output || outcome == "answered" {
            assert_eq!(serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap()["stream"], true);
        }
    }
    if let Some((issued, checkpoint)) = checkpoint {
        assert_eq!((status.dispatch, status.output, server.requests()), (RouteDispatch::Issued, RouteOutput::Committed, 1), "{outcome}");
        let proof = commands::proof(harness.handle(), ticket).await.unwrap();
        assert_eq!(proof.output_message_id, issued.output_message_id);
        let rows = saved["message"].as_array().unwrap();
        if outcome == "answered" {
            assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
            assert_eq!(serde_json::to_value(&proof).unwrap()["receipts"]["output"]["sourceSequence"], "2");
            assert_eq!(rows.len(), checkpoint.len());
            assert_eq!(&rows[..before.len()], before.as_slice());
            assert_eq!(rows.last().unwrap()["chatId"], checkpoint.last().unwrap()["chatId"]);
            assert_eq!(rows.last().unwrap()["data"], "{{inlay::photo}}");
            assert_eq!(name, "Typed name");
            assert_eq!(saved["scriptstate"]["$prior"], "Synthetic response.");
            assert_eq!(saved["scriptstate"]["$legacy"], "Error: Image generation failed");
            assert_eq!(saved["scriptstate"]["$pic"], "{{inlay::photo}}");
        } else if let Some((pending, receipt)) = deleted {
            assert_eq!(status.phase, Phase::Failed);
            assert_eq!(proof.receipts.output, Some(receipt));
            assert_eq!(saved, pending);
        } else if outcome == "image-failed" {
            assert_eq!(status.phase, Phase::Failed);
            let failure = status.failure.unwrap();
            assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref(), failure.sdk_message),
                ("stage", Some("trigger-image-failed"), Some("output"), None));
            assert_eq!(rows.len(), checkpoint.len());
            assert_eq!(rows.last().unwrap()["data"], "Synthetic response.");
            assert_eq!(name, "Typed name");
            assert_eq!(saved["scriptstate"]["$prior"], "Synthetic response.");
            assert_eq!(saved["scriptstate"]["$legacy"], "Error: Image generation failed");
            assert!(saved["scriptstate"].get("$pic").is_none());
        } else {
            if outcome == "lost" {
                assert_eq!((status.phase, status.cancel_decision), (Phase::Failed, None));
                let failure = status.failure.unwrap();
                assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref(), failure.sdk_message.as_deref()),
                    ("plugin", Some("lost"), Some("output"), Some("Plugin sandbox terminated")));
            } else {
                let reason = if outcome == "stop" { CancelReason::User } else { CancelReason::Edit };
                assert_eq!((status.phase, status.cancel_decision), (Phase::Cancelled, Some(reason)), "{outcome}");
                assert_eq!(proof.receipts.output, issued.receipts.output, "{outcome}");
            }
            assert_eq!(rows, &checkpoint, "{outcome}");
            assert_pre_wait_variables(&saved["scriptstate"], outcome);
            assert!(saved["scriptstate"].get("$legacy").is_none(), "{outcome}");
            assert!(saved["scriptstate"].get("$pic").is_none(), "{outcome}");
            assert!(saved["scriptstate"].get("$name").is_none(), "{outcome}");
        }
        assert_reopened_conversation(harness, saved);
        return;
    }
    if outcome == "answered" {
        assert_eq!((status.phase, name, server.requests()), (Phase::Completed, json!("Typed name"), 1));
        assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
        return;
    }
    let reason = match outcome { "stop" => CancelReason::User, "edit" => CancelReason::Edit, _ => CancelReason::Authority };
    assert_eq!((status.phase, status.cancel_decision, status.dispatch, server.requests()),
        (Phase::Cancelled, Some(reason), RouteDispatch::None, 0), "{outcome}");
    assert_eq!(harness.messages(), before, "{outcome}");
    // A Stop keeps what the trigger wrote after the dialog, as TS does. Another end leaves what the script wrote before it.
    assert_eq!(name, if outcome == "stop" { json!("Typed name") } else if lua { json!("pending") } else { Value::Null }, "{outcome}");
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
    let proof = commands::proof(harness.handle(), ticket).await.unwrap();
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
    let harness = setup_character(&server.origin, json!({}), Some(json!([
        {"role":"user", "data":"<|endoftext|>", "chatId":"synthetic-special-token"}
    ])), json!({
        "emotionImages":[["Happy","assets/happy.png"]],
        "customscript":[{"type":"editprocess","in":"Synthetic greeting","out":"@@emo Happy"}]
    }));
    let host = json!({ "timeZone": { "transitions": [[0, 0]], "end": 8_640_000_000_000_000_i64 }, "regexExcluded": false });
    let Reservation::Ticket { ticket, .. } = harness.reservation_with_host(host).await else { panic!("the send should reserve") };
    let status = harness.execute(&ticket).await;
    assert_eq!(serde_json::to_value(&status).unwrap()["processEmotions"], json!(["Happy"]));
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
    for (streaming, continuing) in [(false, false), (true, false), (true, true)] {
        let effect = if streaming { json!({"type":"v2SendAIprompt","indent":0}) } else { json!({"type":"sendAIprompt"}) };
        let server = serve("200 OK", &(reply(json!("Persisted terminal reply.")) + "\n"), false).await;
        let mut messages = dialog_messages(continuing);
        if let Some(rows) = &mut messages {
            rows[0]["chatId"] = json!("target");
            rows[2] = json!({"role":"user","chatId":"target","data":"Prefix: ","time":42,"futureMessage":"keep"});
        }
        let harness = setup_character(&server.origin, json!({"useStreaming":streaming}), messages.clone(), json!({
            "lowLevelAccess":true,
            "triggerscript":[{"type":"output","conditions":[],"effect":[effect]}]
        }));
        let mut request = harness.reserve_request();
        if continuing {
            request["intent"] = json!({"kind":"continue"});
            request["historyWindow"] = json!({"multiplier":1.0});
        }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}"); };
        harness.execute(&ticket).await;
        let completed = harness.settled(&ticket).await;
        bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
        commands::forget_host(&ticket);
        let status = harness.status(&ticket).await;
        assert!(status.resend_chat && status.follow_up.is_none());
        assert_eq!((status.character_id.as_str(), status.conversation_id.as_str(), status.phase),
            ("character", "conversation", Phase::Completed));
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        assert_eq!(proof.output_message_id, Some(completed.message_id));
        assert_eq!(harness.execute(&ticket).await.phase, Phase::Completed);
        assert_eq!(server.requests(), 1);
        assert_eq!(serde_json::from_slice::<Value>(&server.bodies()[0]).unwrap()["stream"], streaming);
        if let Some(mut expected) = messages {
            use crate::persistent_store::generation::TerminalDecision;
            assert_eq!(status.message_id, "target");
            let Harness { app, _directory } = harness;
            drop(app);
            let store = PersistentStore::open(_directory.path()).unwrap();
            let execution = store.generation_execution(&ticket).unwrap().unwrap();
            assert!(matches!(execution.terminal, Some(TerminalDecision::Normal { resend_chat: true, .. })));
            expected[2]["data"] = json!("Prefix: Persisted terminal reply.");
            let stored = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            assert!(stored["message"][2]["generationInfo"]["generationId"].is_string());
            expected[2]["generationInfo"] = stored["message"][2]["generationInfo"].clone();
            expected[2]["promptInfo"] = json!({});
            assert_eq!(stored["message"], expected);
        }
    }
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

fn setup_reroll(origin: &str, settings: Value) -> Harness {
    let mut data = fixture();
    data["root"]["ollamaURL"] = json!(origin);
    for (key, value) in settings.as_object().unwrap() { data["root"][key] = value.clone(); }
    let mut original = data["messages"][1].clone();
    original["chatId"] = json!("old-reply");
    original["responseVariants"] = json!({"groupId":"old-reply","selectedId":"old",
        "candidates":[{"id":"old","messages":[original]}]});
    data["conversation"]["message"] = data["messages"].clone();
    data["conversation"]["rerollRecovery"] = json!({"attemptId":"reroll","phase":"generating",
        "startIndex":3,"anchorId":"message-c","original":[original],"responseCount":1,"outputs":{}});
    data["character"]["chats"] = json!([data["conversation"]]);
    let harness = setup_database(data["root"].clone(), with_sub_model(&settings, data["preset"].clone()), data["character"].clone());
    harness.state().claim_renderer_document("1-live").unwrap();
    harness
}

async fn finish_reroll(harness: &Harness, ticket: &Ticket, action: &str, document: &str) -> StoreResult<Value> {
    let request = serde_json::from_value(json!({"ticket":ticket,"action":action,"document":document})).unwrap();
    commands::finish_reroll(harness.handle(), request).await.map(|outcome| json!(outcome))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reroll_recovers_once_only_after_the_initiating_document_is_replaced() {
    for scenario in ["detached", "reset", "stop"] {
        let server = serve("200 OK", &reply(json!("Delivered after reset.")), true).await;
        let harness = setup_reroll(&server.origin, json!({}));
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        server.requested(1).await;
        harness.issued(&ticket).await;
        if scenario != "stop" { harness.state().reset_renderer_session().unwrap(); }
        if scenario == "detached" { harness.state().claim_renderer_document("2-reopened").unwrap(); }
        server.release();
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.output), (Phase::Completed, RouteOutput::Committed));
        assert!(status.reroll_pending && !status.pending_commit);
        let before = harness.conversation();
        let paid = &before["message"][3];
        assert_eq!(paid["data"], "Delivered after reset.");
        assert_eq!(paid["chatId"], status.message_id);
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        assert!(proof.receipts.output.is_some());
        let revision = harness.revision();
        if scenario == "stop" {
            let cancelled = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!(cancelled.phase, Phase::Completed);
            assert!(!cancelled.reroll_pending);
            harness.state().claim_renderer_document("2-reopened").unwrap();
            assert_eq!(finish_reroll(&harness, &ticket, "recover", "2-reopened").await.unwrap(), json!({"kind":"released"}));
            assert!(harness.active().await.is_empty());
            assert_eq!(harness.conversation(), before);
            assert_eq!(server.requests(), 1);
            continue;
        }
        commands::forget_host(&ticket);
        if scenario == "reset" {
            let active = commands::active(harness.handle()).await.unwrap();
            assert_eq!(active.len(), 1);
            assert!(!active[0].reroll_detached, "reset and host eviction do not replace the document");
            assert_eq!(finish_reroll(&harness, &ticket, "recover", "1-live").await.unwrap(), json!({"kind":"pending"}));
            harness.state().claim_renderer_document("2-reopened").unwrap();
        }
        let active = commands::active(harness.handle()).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].ticket, ticket);
        assert!(active[0].reroll_detached && active[0].reroll_pending);
        let cancelled = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        assert_eq!(cancelled.phase, Phase::Completed);
        assert!(cancelled.reroll_pending, "a stale Stop cannot discard a detached reply");
        let error = finish_reroll(&harness, &ticket, "release", "1-live").await.unwrap_err();
        assert_eq!(json!(error), json!({"code":"validation","message":"native-generation:renderer-document"}));
        assert_eq!(harness.revision(), revision);
        assert_eq!(harness.conversation(), before);

        let result = finish_reroll(&harness, &ticket, "recover", "2-reopened").await.unwrap();
        assert_eq!(result["kind"], "projected");
        assert_eq!(result["revision"], revision + 1);
        assert_eq!(result["characterId"], "character");
        assert_eq!(result["conversationId"], "conversation");
        let keys = result["affectedUnitKeys"].as_array().unwrap().iter().map(|key| key.as_str().unwrap()).collect::<BTreeSet<_>>();
        assert_eq!(keys, BTreeSet::from([messages_key().as_str(), r#"["conversation","character","conversation","rerollRecovery"]"#]));
        let saved = harness.conversation();
        assert!(saved.get("rerollRecovery").is_none());
        let visible = &saved["message"][3];
        assert_eq!(visible["chatId"], "old-reply");
        assert_eq!(visible["data"], paid["data"]);
        let variants = &visible["responseVariants"];
        assert_eq!(variants["candidates"].as_array().unwrap().len(), 2);
        assert_eq!(variants["selectedId"], variants["candidates"][1]["id"]);
        assert_eq!(variants["candidates"][1]["messages"], json!([paid]));
        assert_eq!(finish_reroll(&harness, &ticket, "recover", "2-reopened").await.unwrap(), result);
        assert_eq!(harness.revision(), revision + 1);
        assert!(harness.active().await.is_empty());
        let after = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        assert_eq!(after.output_message_id.as_deref(), Some(status.message_id.as_str()));
        assert_eq!(after.receipts, proof.receipts);
        assert_eq!(server.requests(), 1);
        assert_reopened_conversation(harness, saved);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reroll_live_commit_selects_the_completed_automatic_child() {
    let server = serve("200 OK", &reply(json!("Short.")), false).await;
    let count = crate::native_tokenizer::count_generation_text(
        risunest_tokenizer::tiktoken::Encoding::Cl100kBase, "Short.").unwrap();
    let harness = setup_reroll(&server.origin, json!({"autoContinueMinTokens":count + 1}));
    let parent = harness.reserve().await;
    harness.execute(&parent).await;
    let first = harness.settled(&parent).await;
    let mut request = harness.reserve_request();
    request["intent"] = json!(first)["followUp"].clone();
    assert_eq!(request["intent"]["kind"], "continue");
    request["intent"]["parentTicket"] = json!(parent);
    let Reservation::Ticket { ticket, .. } = harness.reserve_request_value(request).await.unwrap()
        else { panic!("the reroll continuation must be reserved"); };
    harness.execute(&ticket).await;
    let child = harness.settled(&ticket).await;
    assert_eq!(child.phase, Phase::Completed);
    assert!(child.follow_up.is_none());
    assert_eq!(harness.active().await, [ticket.clone()]);
    let paid = harness.messages().pop().unwrap();
    assert_eq!(paid["chatId"], child.message_id);
    assert_eq!(paid["data"], "Short.Short.");
    let result = finish_reroll(&harness, &ticket, "commit", "1-live").await.unwrap();
    assert_eq!(result["kind"], "projected");
    let saved = harness.conversation();
    assert!(saved.get("rerollRecovery").is_none());
    let visible = &saved["message"][3];
    assert_eq!(visible["chatId"], "old-reply");
    assert_eq!(visible["responseVariants"]["candidates"][1]["messages"], json!([paid]));
    assert_eq!(server.requests(), 2);
    assert_reopened_conversation(harness, saved);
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
    let ticket = harness.reserve().await;
    harness.execute(&ticket).await;
    server.requested(1).await;
    assert_eq!(harness.issued(&ticket).await.phase, Phase::Running);
    let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.output_message_id.clone()), ("issued", affected_keys(), None));
    assert!(proof.receipts.normalization.is_some() && proof.receipts.output.is_none() && !proof.failed_with_output);
    assert_effect_receipts(&proof);
    let rows = harness.messages();
    assert!(uuid::Uuid::parse_str(rows[2]["chatId"].as_str().unwrap()).is_ok());

    let metadata = json!({ "read": "conversationMetadata", "characterId": "character", "conversationId": "conversation" });
    let window = json!({ "read": "conversationWindow", "query": { "characterId": "character", "conversationId": "conversation",
        "anchorMessageId": rows[1]["chatId"], "anchorOccurrence": "first", "before": 0, "after": 1 } });
    let take_over = |document: &str| {
        let request = json!({ "lease": format!("snapshot-{}", uuid::Uuid::new_v4()), "document": document, "reads": [metadata, window] });
        let (request, lease) = (serde_json::from_value(request.clone()).unwrap(), request["lease"].as_str().unwrap().to_owned());
        let answer = commands::proof_for_takeover(harness.handle(), ticket.clone(), Some(request));
        async move { (json!(answer.await.unwrap()), lease) }
    };
    let leased = |lease: &str| with_store(harness.state(), |store| Ok(store.has_revision_lease(lease))).unwrap();
    harness.state().claim_renderer_document("page").unwrap();
    let (answer, lease) = take_over("page").await;
    assert_eq!((&answer["at"], &answer["affectedUnitKeys"]), (&json!("issued"), &json!(affected_keys())));
    let takeover = &answer["takeover"];
    assert_eq!((&takeover["lease"], &takeover["revision"]), (&json!(lease), &json!(harness.revision())));
    let reads: Vec<_> = takeover["reads"].as_array().unwrap().iter().map(|read| read["read"].as_str().unwrap()).collect();
    assert_eq!(reads, ["conversationMetadata", "conversationWindow", "rootSelection", "characterFields"]);
    assert_eq!(takeover["reads"][0]["value"]["value"]["totalMessages"], 3);
    // The question with the ID that the send assigned.
    assert_eq!(takeover["reads"][1]["value"]["value"]["messages"], json!(rows[1..3]));
    assert!(leased(&lease));
    // The page was replaced while its request ran. The proof still answers and leaves no lease.
    harness.state().claim_renderer_document("next").unwrap();
    let (answer, lease) = take_over("page").await;
    assert_eq!((&answer["at"], answer.get("takeover")), (&json!("issued"), None));
    assert!(!leased(&lease));

    server.release();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    let terminal = commands::proof(harness.handle(), ticket).await.unwrap();
    assert_effect_receipts(&terminal);
    assert_eq!((terminal.at, terminal.affected_unit_keys), ("completed", affected_keys()));
    assert!(terminal.receipts.output.is_some() && terminal.output_message_id.is_some());
    assert_eq!(server.requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proof_before_dispatch_names_the_units_stored_so_far() {
    use super::{operation::Start, preparation_effects::PreparedVariablePlan};
    use crate::persistent_store::generation::{DispatchClaim, TerminalDecision};
    let harness = setup("http://localhost", json!({}), None);
    let ticket = harness.reserve().await;
    let reserved = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    assert_eq!((reserved.at, reserved.revision, reserved.receipts.effects.len()), ("preparing", harness.revision(), 0));
    let owner = with_store_mut(harness.state(), |store| {
        let Start::Started { owner, .. } = store.generation_start_preparation(&ticket)? else { panic!("not started") };
        store.generation_ensure_history_ids(&owner).unwrap();
        Ok(owner)
    }).unwrap();
    let started = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    assert_eq!((started.at, started.revision, started.receipts.effects.len()), ("preparing", harness.revision(), 1));
    assert!(started.affected_unit_keys.iter().any(|key| key == r#"["character","character","lastInteraction"]"#));
    let variables = r#"["conversation","character","conversation","scriptstate"]"#;
    assert!(!started.affected_unit_keys.iter().any(|key| key == variables));
    let lifecycle = uuid::Uuid::new_v4().to_string();
    let plan = PreparedVariablePlan { original: [("$mood".into(), None)].into(), assignments: vec![("mood".into(), json!("calm"))],
        selected_preset_id: Some("preset-a".into()), ..Default::default() };
    with_store_mut(harness.state(), |store| {
        store.generation_mark_ready_owned(&owner, &lifecycle)?;
        store.generation_send_variables(&owner, &lifecycle, &plan)
    }).unwrap();
    let written = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    assert_eq!((written.at, written.revision, written.receipts.effects.len()), ("preparing", harness.revision(), 2));
    assert!(written.revision > started.revision && written.affected_unit_keys.iter().any(|key| key == variables));
    assert!(written.output_message_id.is_none() && written.receipts.output.is_none() && !written.failed_with_output);
    // Reading the proof left the preparation running.
    with_store_mut(harness.state(), |store| {
        store.generation_send_memory(&owner, &lifecycle, None)?;
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle)?, DispatchClaim::Issued { .. }));
        Ok(())
    }).unwrap();
    assert_eq!(commands::proof(harness.handle(), ticket.clone()).await.unwrap().at, "issued");
    with_store_mut(harness.state(), |store| store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User })).unwrap();
    assert_eq!(commands::proof(harness.handle(), ticket).await.unwrap().at, "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn variable_receipts_reach_issued_failed_and_cancelled_command_proofs() {
    use super::{inputs::PreparationError, operation::Start, preparation_effects::preparation_variables};
    use crate::persistent_store::generation::{DispatchClaim, TerminalDecision};
    use risunest_ir::{stage::Effect, Budget, Limits, Text, Value as Ir};
    // A variable receipt names the variables and session metadata units it may have written.
    let variable_keys = [r#"["conversation","character","conversation","scriptstate"]"#,
        r#"["conversation","character","conversation","note"]"#, r#"["conversation","character","conversation","authorNotePreset"]"#,
        r#"["conversation","character","conversation","lastMemory"]"#];
    for written in [false, true] {
        for (disposition, memory) in [("issued", Some("Synthetic proof memory.")), ("issued", None),
            ("failed", None), ("cancelled", Some("Synthetic proof memory."))] {
            let mut messages = fixture()["messages"].clone();
            messages[2].as_object_mut().unwrap().remove("chatId");
            let harness = setup("http://localhost", json!({}), Some(messages));
            let ticket = harness.reserve().await;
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
                let before = store.generation_effects_evidence(&ticket)?.unwrap();
                assert_eq!((before.affected_unit_keys, before.receipts.len()),
                    (vec![r#"["root","statics"]"#.to_owned(), r#"["character","character","lastInteraction"]"#.into()], 1));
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
            let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
            expected_keys.push(messages_key());
            assert!(proof.receipts.normalization.is_some());
            assert_eq!((proof.at, proof.affected_unit_keys.clone(), proof.receipts.effects.len()),
                (disposition, expected_keys, expected_receipts));
            assert!(proof.receipts.output.is_none() && proof.output_message_id.is_none());
            if let Some(receipt) = variable_receipt {
                assert_eq!(proof.receipts.effects[1], receipt);
            }
            assert_effect_receipts(&proof);
            let repeated = commands::proof(harness.handle(), ticket).await.unwrap();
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

    let harness = setup_character("http://localhost", json!({}), None, json!({"triggerscript":[
        {"comment":"","type":"start","conditions":[],"effect":[{"type":"v2SetCharacterDesc","valueType":"value","value":"start","indent":0}]},
        {"comment":"","type":"output","conditions":[],"effect":[{"type":"v2SetPersonaDesc","valueType":"value","value":"reply","indent":0}]}
    ]}));
    let Reservation::Ticket { ticket, record_keys, .. } = harness.reservation().await else { panic!("not reserved") };
    let persona = r#"["persona","persona-a","personaPrompt"]"#;
    assert_eq!(record_keys, [r#"["character","character","desc"]"#, persona]);
    let owner = with_store_mut(harness.state(), |store| {
        let Start::Started { owner, .. } = store.generation_start_preparation(&ticket)? else { panic!("preparing owner") };
        Ok(owner)
    }).unwrap();
    let preparing = commands::active(harness.handle()).await.unwrap();
    assert_eq!(preparing.len(), 1);
    assert_eq!(preparing[0].output_record_keys, record_keys);
    with_store_mut(harness.state(), |store| {
        store.generation_ensure_history_ids(&owner).unwrap();
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle)?;
        store.generation_send_variables(&owner, &lifecycle, &Default::default())?;
        store.generation_send_memory(&owner, &lifecycle, None)?;
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle)?, DispatchClaim::Issued { .. }));
        Ok(())
    }).unwrap();
    let issued = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    let variables = r#"["conversation","character","conversation","scriptstate"]"#;
    let note = r#"["conversation","character","conversation","note"]"#;
    assert_eq!(issued.at, "issued");
    assert_eq!(issued.output_record_keys, [persona]);
    let active = commands::active(harness.handle()).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].output_record_keys, [persona]);
    assert!(!issued.affected_unit_keys.iter().any(|key| key == variables || key == note));
    let revision = with_store_mut(harness.state(), |store| {
        let snapshot = store.generation_owned_preparation_snapshot(&owner)?.unwrap();
        let budget = super::ollama_decode::tests::budget(&super::ollama_decode::Cancellation::new());
        let plan = buffered_response_variables(&snapshot, vec![ResponseEffect::Conversation(Effect::ChatVariable {
            name: Text::from_str("mood", &budget).unwrap(),
            value: Ir::Text(Text::from_str("bright", &budget).unwrap()),
        })], Some(snapshot.history.total())).unwrap();
        let reply = Checkpoint { sequence: 1, text: "Synthetic stored reply.".into() };
        let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
            max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, plugin_provider: None, memory_time: Default::default(), empty: false };
        store.generation_output_commit(&owner, &reply, &plan, &info)?;
        store.generation_settle_owned(&owner, TerminalDecision::Normal { sequence: 1,
            output_hash: risunest_sync_wire::hash(reply.text.as_bytes()), follow_up: None, resend_chat: false })?;
        store.revision()
    }).unwrap();
    let terminal = commands::proof(harness.handle(), ticket).await.unwrap();
    assert_eq!((terminal.at, terminal.revision), ("completed", revision));
    assert!(terminal.output_record_keys.is_empty());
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
            assert!(status.recovering && !status.reply_kept && !status.streaming);
            assert_eq!(with_store(app.state(), |store| store.revision()).unwrap(), revision);
        }
        let status = commands::status(app.handle().clone(), ticket.clone(), None).await.unwrap();
        assert_eq!((status.phase, status.dispatch, status.character_id.as_str(), status.conversation_id.as_str()),
            (Phase::Interrupted, RouteDispatch::Uncertain, "character", "conversation"));
        assert!(!status.diagnostics_available);
        assert!(commands::active(app.handle().clone()).await.unwrap().is_empty());
        let proof = commands::proof(app.handle().clone(), ticket.clone()).await.unwrap();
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

// The library refuses the reply again and again while the app runs on. The send waits for the next process, and only its own
// chat waits with it.
// Two chats with the same messages. The first one can lack the ID of its last message.
fn two_chats(origin: &str, streaming: bool, all_ids: bool) -> Harness {
    let source = fixture();
    let mut database = source["root"].clone();
    database["ollamaURL"] = json!(origin);
    database["useStreaming"] = json!(streaming);
    let mut character = source["character"].clone();
    character["chats"] = json!(["conversation", "other"].map(|id| {
        let mut chat = source["conversation"].clone();
        (chat["id"], chat["message"]) = (json!(id), source["messages"].clone());
        if id == "conversation" && !all_ids { chat["message"].as_array_mut().unwrap().last_mut().unwrap().as_object_mut().unwrap().remove("chatId"); }
        chat
    }));
    setup_database(database, source["preset"].clone(), character)
}

fn refuse_messages(harness: &Harness) {
    with_store(harness.state(), |store| Ok(store.library_rows().execute_batch(
        "CREATE TRIGGER synthetic_refusal BEFORE INSERT ON messages WHEN NEW.conversation_id='conversation'
            BEGIN SELECT RAISE(ABORT,'synthetic refusal'); END;").unwrap())).unwrap();
}

async fn only_the_first_chat_waits(harness: &Harness, ticket: &Ticket) {
    let again = harness.reserve().await;
    let refused = bounded(commands::execute(harness.handle(), again)).await;
    assert!(matches!(&refused, Err(crate::persistent_store::StoreError::Validation { message }) if message == "native-generation:target-active"), "{refused:?}");
    let mut request = harness.reserve_request();
    request["conversationId"] = json!("other");
    let Reservation::Ticket { ticket: other, .. } = harness.reserve_request_value(request).await.unwrap() else { panic!("not reserved") };
    harness.execute(&other).await;
    assert_eq!(harness.settled(&other).await.phase, Phase::Completed);
    let last = |id: &str| with_store(harness.state(), |store| store.read_conversation("character", id, None)).unwrap().unwrap()
        .value["message"].as_array().unwrap().last().unwrap()["data"].clone();
    assert_eq!(last("other"), "Kept.");
    assert_ne!(last("conversation"), "Kept.");
    assert!(harness.status(ticket).await.recovering);
}

async fn archive(harness: &Harness) -> crate::persistent_store::StoreResult<crate::persistent_store::RevisionResult> {
    let revision = with_store(harness.state(), |store| store.revision()).unwrap();
    bounded(crate::persistent_store::commands::archive_character(harness.handle(), "character".into(), revision, uuid::Uuid::new_v4().to_string())).await
}

// The user does not have to start the app again to archive the character. A reply that the library still refuses is not lost by it.
async fn the_archive_ends_the_waiting_send(harness: &Harness, ticket: &Ticket, still_refused: bool, last: &str) {
    if still_refused {
        let refused = archive(harness).await.unwrap_err();
        assert!(refused.to_string().contains("synthetic refusal"), "{refused:?}");
        assert!(harness.status(ticket).await.recovering);
    }
    with_store(harness.state(), |store| Ok(store.library_rows().execute_batch("DROP TRIGGER synthetic_refusal").unwrap())).unwrap();
    let mut archived = archive(harness).await;
    // Since the refusal the send tries again by itself too, so it can store its reply after the revision was read.
    if still_refused && matches!(archived, Err(crate::persistent_store::StoreError::RevisionConflict { .. })) { archived = archive(harness).await; }
    archived.unwrap();
    let status = harness.status(ticket).await;
    assert_eq!((status.phase, status.pending_commit, status.recovering), (Phase::Interrupted, false, false));
    assert!(commands::active(harness.handle()).await.unwrap().is_empty());
    assert_eq!(commands::proof(harness.handle(), ticket.clone()).await.unwrap().at, "interrupted");
    with_store_mut(harness.state(), |store| store.restore_character("character", store.revision()?)).unwrap();
    assert_eq!(harness.messages().last().unwrap()["data"], last);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preparation_that_cannot_be_stored_holds_only_its_own_chat_while_the_process_runs() {
    let server = serve("200 OK", &reply(json!("Kept.")), false).await;
    let harness = two_chats(&server.origin, false, false);
    let last = harness.messages().last().unwrap()["data"].as_str().unwrap().to_owned();
    let ticket = harness.reserve().await;
    refuse_messages(&harness);
    let _ = bounded(commands::execute(harness.handle(), ticket.clone())).await;
    let status = harness.wait_until(&ticket, |status| status.recovering).await;
    assert_eq!((&status.phase, status.dispatch, status.pending_commit, status.reply_kept), (&Phase::Running, RouteDispatch::None, true, false));
    assert_eq!(server.requests(), 0);
    let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
    assert_eq!((proof.at, proof.output_message_id.clone()), ("preparing", None));
    only_the_first_chat_waits(&harness, &ticket).await;
    the_archive_ends_the_waiting_send(&harness, &ticket, false, &last).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_that_cannot_be_stored_holds_only_its_own_chat_while_the_process_runs() {
    for streaming in [false, true] {
        let body = if streaming { "{\"message\":{\"role\":\"assistant\",\"content\":\"Kept.\"},\"done\":false}\n{\"done\":true}\n".to_owned() }
            else { reply(json!("Kept.")) };
        let server = serve("200 OK", &body, true).await;
        let harness = two_chats(&server.origin, streaming, true);
        let ticket = harness.reserve().await;
        let execute = spawn_execute(&harness, &ticket);
        server.requested(1).await;
        let mut status = harness.issued(&ticket).await;
        assert_eq!(archive(&harness).await.unwrap_err().to_string(), "Character character has a reply in progress");
        refuse_messages(&harness);
        // The page always waits with the status it knows. No such read may last until its own limit.
        let read = |known: &commands::RouteStatus| tokio::spawn(tokio::time::timeout(Duration::from_millis(commands::MAX_STATUS_WAIT_MS - 5_000),
            commands::status_after(harness.handle(), ticket.clone(), Some(commands::MAX_STATUS_WAIT_MS), Some(known.into()))));
        let waiting = commands::observe_status_wait(&ticket);
        let parked = read(&status);
        bounded(waiting.notified()).await;
        server.release();
        let mut told = parked.await.unwrap();
        loop {
            status = told.expect("a waiting page was not told").unwrap();
            if status.recovering { break; }
            told = read(&status).await.unwrap();
        }
        let _ = bounded(execute).await.unwrap();
        assert_eq!((&status.phase, status.pending_commit, status.output, status.streaming, status.reply_kept),
            (&Phase::Running, true, RouteOutput::Unavailable, false, true), "{streaming}");
        // A page that has not seen this yet is told at once.
        let seen = json!({"phase":"running", "dispatch":"issued", "checkpoint":status.checkpoint, "committedRevision":status.committed_revision,
            "pendingCommit":true, "preparationReady":true, "output":"unavailable", "cancelDecision":null,
            "diagnosticsAvailable":status.diagnostics_available, "streaming":status.streaming});
        let waiting = commands::observe_status_wait(&ticket);
        tokio::select! {
            biased;
            _ = waiting.notified() => panic!("missed the refused commit, {streaming}"),
            told = bounded(commands::status_after(harness.handle(), ticket.clone(), Some(commands::MAX_STATUS_WAIT_MS), Some(serde_json::from_value(seen).unwrap()))) =>
                assert!(told.unwrap().recovering, "{streaming}"),
        }
        assert!(commands::active(harness.handle()).await.unwrap()[0].recovering, "{streaming}");
        // The page takes what the send stored before.
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        assert_eq!((proof.at, proof.output_message_id.clone()), ("issued", None), "{streaming}");
        assert_effect_receipts(&proof);
        only_the_first_chat_waits(&harness, &ticket).await;
        the_archive_ends_the_waiting_send(&harness, &ticket, streaming, "Kept.").await;
    }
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
    assert!(commands::proof(harness.handle(), ticket).await.is_err());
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
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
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
        let (_aborted, aborted) = super::preparation_owner::tests::observe_service_aborted(&control);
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
        // The caller's leaving reaches the queued step through the preparation's own task.
        bounded(aborted).await.unwrap();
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
        let proof = commands::proof(harness.handle(), ticket).await.unwrap();
        assert_eq!(proof.affected_unit_keys, if accepted { affected_keys() } else { effect_keys() });
        assert_effect_receipts(&proof);
    }
}

// The page that lost its exchange can be behind the core, so the core decides whether there is a paid reply to keep.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_of_an_unsent_send_leaves_a_dispatched_one_alone() {
    for (stopped, sent) in [(false, false), (true, false), (false, true)] {
        let case = format!("stopped={stopped} sent={sent}");
        let server = serve("200 OK", &reply(json!("Paid reply.")), true).await;
        let harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve().await;
        let gate = commands::hold_handoff(&ticket, sent);
        let execute = spawn_execute(&harness, &ticket);
        bounded(gate.reached.notified()).await;
        if sent { server.requested(1).await; }
        if stopped { commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap(); }
        let answer = commands::cancel_unsent(harness.handle(), ticket.clone(), CancelReason::Authority).await.unwrap();
        assert_eq!(answer.dispatch, if sent { RouteDispatch::Issued } else { RouteDispatch::None }, "{case}");
        gate.release.notify_one();
        server.release();
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        let reason = if stopped { CancelReason::User } else { CancelReason::Authority };
        let expected = if sent { (Phase::Completed, None, RouteDispatch::Issued) } else { (Phase::Cancelled, Some(reason), RouteDispatch::None) };
        assert_eq!((status.phase, status.cancel_decision, status.dispatch), expected, "{case}");
        assert_eq!((server.requests(), harness.messages().last().unwrap()["data"] == "Paid reply."), (usize::from(sent), sent), "{case}");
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
        let proof = commands::proof(harness.handle(), ticket).await.unwrap();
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

// Maintenance waits for admitted operations and not for the end of a send, whose reader is still open when the store
// opens again: the test holds its only thread until then, so nothing has told the send to stop.
#[tokio::test]
async fn device_maintenance_reopens_the_store_beside_a_send_that_waits_for_an_answer() {
    use super::host_port::HostExchange;
    let script = r#"onStart = async(function(id)
        alertInput(id, "?"):await()
        setChatVar(id, "after", "run")
    end)"#;
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let harness = setup_character(&server.origin, json!({}), None, json!({"triggerscript":[
        {"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":script}]}]}));
    with_store_mut(harness.state(), |store| {
        store.history_paging = crate::persistent_store::generation::HistoryPaging { complete: 0, tail: 1 };
        Ok(())
    }).unwrap();
    let Reservation::Ticket { ticket, .. } = reserve_dialog(&harness, false).await else { panic!("not reserved") };
    let execute = spawn_execute(&harness, &ticket);
    let consumer = uuid::Uuid::new_v4().to_string();
    let next = bounded(commands::host_exchange(harness.handle(), ticket.clone(), consumer, true, None, None, Some(25_000))).await.unwrap();
    assert!(matches!(next, HostExchange::Call { .. }), "{next:?}");
    assert_eq!(with_store(harness.state(), |store| Ok(store.active_revision_readers())).unwrap(), 1);
    let maintenance = harness.state().acquire_device_maintenance().unwrap();
    harness.state().reopen_under_maintenance(&maintenance, harness._directory.path()).unwrap();
    drop(maintenance);
    let _ = bounded(execute).await.unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None));
    assert!(harness.conversation()["scriptstate"].get("$after").is_none());
    assert_eq!(server.requests(), 0);
    // The log empties only when nothing reads it any more.
    with_store(harness.state(), |store| store.checkpoint(crate::persistent_store::CheckpointMode::Truncate)).unwrap();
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
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        if segment != 0 { assert_effect_receipts(&proof); }
        assert_eq!(harness.execute(&ticket).await.phase, phase, "{segment}");
        assert_eq!(commands::proof(harness.handle(), ticket).await.unwrap().receipts, proof.receipts, "{segment}");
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
        let proof = commands::proof(harness.handle(), ticket.clone()).await.unwrap();
        assert_eq!(proof.at, "failed");
        bounded(async { while !commands::finished(&ticket) { tokio::task::yield_now().await; } }).await;
        commands::forget_host(&ticket);
        let reopened = harness.status(&ticket).await;
        assert_eq!(reopened.phase, Phase::Failed);
        let failure = reopened.failure.unwrap();
        assert_eq!((failure.category.as_str(), failure.sdk_message), ("memory", None));
        assert_eq!(harness.execute(&ticket).await.phase, Phase::Failed);
        assert_eq!(commands::proof(harness.handle(), ticket).await.unwrap().receipts, proof.receipts);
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
    let proof = commands::proof(harness.handle(), ticket).await.unwrap();
    assert_eq!((proof.at, proof.affected_unit_keys.clone()), ("cancelled", interaction_keys()));
    assert_effect_receipts(&proof);
    assert_eq!(server.requests(), 0);
    drop(release);
}
