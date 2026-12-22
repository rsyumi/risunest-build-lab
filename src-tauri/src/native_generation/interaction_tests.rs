use super::*;
use crate::native_generation::host_port::HostExchange;
use crate::native_generation::ollama_transport_tests::generation::loopback;
use crate::native_script::input_host::{exchange, shared, HostEnd};
use serde_json::json;

const DOCUMENT: &str = "00000000-0000-0000-0000-000000000001";
const AGENT: &str = "Mozilla/5.0 (Synthetic) RisuNest-command-test";

type Store = Arc<Mutex<PersistentStore>>;

fn stored_database(mut database: Value) -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let characters = database.as_object_mut().unwrap().remove("characters").unwrap();
    let presets = database.as_object_mut().unwrap().remove("botPresets").unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &database).unwrap();
    store.replace_put_presets(&stage.staging_id, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage.staging_id, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
    (directory, Arc::new(Mutex::new(store)))
}

fn lock(store: &Store) -> MutexGuard<'_, PersistentStore> { store.lock().unwrap_or_else(PoisonError::into_inner) }

fn conversation(store: &PersistentStore) -> Value { store.read_conversation("character", "conversation", None).unwrap().unwrap().value }

fn seen(store: &PersistentStore) -> Value {
    let conversation = conversation(store);
    json!({ "scriptstate": conversation.get("scriptstate").cloned().unwrap_or_else(|| json!({})),
        "rows": conversation["message"].as_array().unwrap().iter().map(|row| row["data"].clone()).collect::<Vec<_>>() })
}

/// Another writer's change of the conversation, such as an edit or a received sync.
fn change(store: &mut PersistentStore, during: &str) {
    let target = target(store);
    let view = store.script_read_view(&target).unwrap();
    let (existence, fence) = (view.existence.clone(), view.messages.clone());
    view.close().unwrap();
    let rows = conversation(store)["message"].as_array().unwrap().clone();
    let row = |text: &str| json!({ "role": "user", "data": text, "chatId": "message-other" });
    let splice = |start: usize, delete_count: i64, messages: Vec<Value>| vec![Splice { start: start as i64, delete_count, messages }];
    let edited = |at: usize| { let mut row = rows[at].clone(); row["data"] = json!("Changed meanwhile."); splice(at, 1, vec![row]) };
    let (splices, variables) = match during {
        "append" => (splice(rows.len(), 0, vec![row("Added meanwhile.")]), Vec::new()),
        "edit-other" => (edited(0), Vec::new()),
        "edit-same" => (edited(1), Vec::new()),
        "insert-before" => (splice(0, 0, vec![row("Inserted meanwhile.")]), Vec::new()),
        "remove-edited" => (splice(1, 1, Vec::new()), Vec::new()),
        "variable" => (Vec::new(), vec![("shared".into(), ScriptVariable::Value(json!("theirs"))), ("other".into(), ScriptVariable::Value(json!("1")))]),
        other => panic!("unknown change {other}"),
    };
    let attempt = store.script_prepare(&target, &existence, Some(&fence), &BTreeMap::new(), &splices, &variables).unwrap().attempt.unwrap();
    assert!(matches!(store.script_issue(&attempt).unwrap(), Resolution::Committed(_)));
}

fn target(store: &PersistentStore) -> Target {
    Target { character_id: "character".into(), conversation_id: "conversation".into(), library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap() }
}

fn host() -> HostCapture {
    let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
    host.page_calls = true;
    host
}

/// The page's side of one press: it commits what the run hands over and answers its calls.
#[derive(Clone)]
struct Page {
    store: Store,
    operation: String,
    answers: Arc<Mutex<VecDeque<String>>>,
    during: Arc<Mutex<Option<String>>>,
    events: Arc<Mutex<Vec<Value>>>,
    left: Arc<AtomicBool>,
    replies: Arc<Mutex<Vec<InteractionReply>>>,
}

impl Page {
    fn new(store: &Store) -> Self {
        crate::native_generation::commands::host_init(AGENT).unwrap();
        Self { store: Arc::clone(store), operation: uuid::Uuid::new_v4().to_string(), answers: Arc::default(), during: Arc::default(),
            events: Arc::default(), left: Arc::default(), replies: Arc::default() }
    }

    fn call(&self, step: InteractionStep) -> StoreResult<InteractionReply> {
        let mut store = lock(&self.store);
        let target = target(&store);
        let request = InteractionRequest { operation: self.operation.clone(), character_id: target.character_id, conversation_id: target.conversation_id,
            expected_revision: store.revision().unwrap(), library_identity: target.library_identity, binding_authority: target.binding_authority, step };
        interaction_in(&mut store, request, |agent| Ok(Resources { host: OwnerHost::new(agent)?, cache: None, draws: Draws::Fresh }))
    }

    fn start(&self, action: &Action, host: HostCapture) -> InteractionReply {
        self.call(InteractionStep::Start { action: action.clone(), effective_preset_id: "preset-a".into(), user_agent: AGENT.into(), host: Box::new(host) })
            .unwrap()
    }

    async fn status(&self, cancel: bool) -> InteractionReply { status(&self.operation, cancel, Duration::from_secs(1)).await }

    /// Runs the press to its end as the client does.
    async fn press(&self, action: &Action, host: HostCapture) -> InteractionReply {
        let pump = tokio::spawn(self.clone().serve());
        let this = self.clone();
        let action = action.clone();
        let mut reply = tokio::task::spawn_blocking(move || this.start(&action, host)).await.unwrap();
        loop {
            self.replies.lock().unwrap().push(reply.clone());
            reply = match reply {
                InteractionReply::Pending | InteractionReply::Committed { end: None, .. } => self.status(false).await,
                InteractionReply::Ready { .. } if self.left.load(Ordering::Acquire) => self.status(true).await,
                InteractionReply::Ready { segment, .. } => {
                    let this = self.clone();
                    tokio::task::spawn_blocking(move || this.call(InteractionStep::Commit { segment }).unwrap()).await.unwrap()
                }
                reply => { pump.await.unwrap(); return reply; }
            };
        }
    }

    async fn serve(self) {
        let mut answer = None;
        let mut holding = None;
        loop {
            let reply = exchange(shared(), &self.operation, DOCUMENT, true, holding.map(risunest_sync_wire::stamp::DecimalU64), answer.take(),
                Some(200), None::<HostEnd>).await.unwrap();
            holding = None;
            let reply = match reply { HostExchange::Closed => return, reply => serde_json::to_value(reply).unwrap() };
            if reply["state"] != "call" { continue; }
            let id: u64 = reply["id"].as_str().unwrap().parse().unwrap();
            let value = self.answer(&reply["call"]);
            holding = Some(id);
            answer = Some(serde_json::from_value(json!({ "id": id.to_string(), "index": 0, "last": true, "text": value.to_string() })).unwrap());
        }
    }

    fn answer(&self, call: &Value) -> Value {
        assert_eq!(call["kind"], "dialog", "{call}");
        let kind = call["type"].as_str().unwrap();
        let msg = match call["msg"].as_array() {
            Some(options) => {
                let display = call["display"].as_str().map(|display| format!("__DISPLAY__{display}||")).unwrap_or_default();
                format!("{display}{}", options.iter().map(|option| option.as_str().unwrap()).collect::<Vec<_>>().join("||"))
            }
            None => call["msg"].as_str().unwrap().to_owned(),
        };
        let shown = if kind == "confirm" { "ask" } else { kind };
        if matches!(kind, "normal" | "error") {
            self.events.lock().unwrap().push(json!({ "kind": "dialog", "type": shown, "msg": msg }));
            return json!({ "ok": true });
        }
        let mut store = lock(&self.store);
        self.events.lock().unwrap().push(json!({ "kind": "dialog", "type": shown, "msg": msg, "stored": seen(&store) }));
        match self.during.lock().unwrap().take().as_deref() {
            None => {}
            Some("leave") => self.left.store(true, Ordering::Release),
            Some(during) => change(&mut store, during),
        }
        let answer = self.answers.lock().unwrap().pop_front().expect("an answer for each dialog");
        json!({ "ok": true, "value": if kind == "confirm" { json!(answer == "yes") } else { json!(answer) } })
    }
}

fn action(value: &Value) -> Action {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    match value["kind"].as_str().unwrap() {
        "trigger" => Action::Trigger { name: text("name").unwrap(), id: text("id") },
        "button" => Action::Button { data: text("data").unwrap() },
        "form" => Action::Form { data: text("data").unwrap(), meta: value["meta"].to_string() },
        other => panic!("unknown action {other}"),
    }
}

fn outcome(reply: &InteractionReply) -> Value {
    let end = match reply {
        InteractionReply::Done { end } | InteractionReply::Committed { end: Some(end), .. } => end,
        reply => return json!(reply),
    };
    if let Some(name) = &end.failed { return json!({ "failed": name }); }
    if let Some(error) = &end.error { return json!({ "error": error }); }
    json!(if end.stopped { "stopped" } else if end.ran { "ran" } else { "nothing" })
}

/// The committed oracle (`benchmarks/rust-core-oracles/interaction.oracle.test.ts`): each press stores what TypeScript
/// stored, asks the same questions over the same stored conversation and ends the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_press_does_what_the_typescript_press_did() {
    use sha2::{Digest, Sha256};
    let cases = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/interaction/run.cases.json"));
    let expected: Value = serde_json::from_slice(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),
        "/../tests/fixtures/rust-core/interaction/run.expected.json"))).unwrap();
    let digest: String = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected["fixtureSha256"].as_str(), Some(digest.as_str()), "the expected file is stale");
    let cases: Value = serde_json::from_slice(cases).unwrap();
    let (cases, recorded) = (cases["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
    assert_eq!(cases.len(), recorded.len());
    let base = &recorded[0]["result"]["database"]["root"];
    let mut different = Vec::new();
    for (case, recorded) in cases.iter().zip(recorded) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(recorded["id"], case["id"]);
        let (result, view) = (&recorded["result"], &recorded["result"]["database"]);
        let mut root = view.get("root").cloned().unwrap_or_else(|| {
            let mut root = base.clone();
            for (key, value) in view["rootChanges"]["set"].as_object().unwrap() { root[key] = value.clone(); }
            for key in view["rootChanges"]["removed"].as_array().unwrap() { root.as_object_mut().unwrap().remove(key.as_str().unwrap()); }
            root
        });
        let mut character = view["character"].clone();
        character["chats"] = json!([view["conversation"]]);
        root["characters"] = json!([character]);
        root["botPresets"] = json!([view["preset"]]);
        let model = model_server(case).await;
        if let Some(server) = &model {
            root["ollamaURL"] = json!(server.origin);
            root["requestRetrys"] = json!(0);
            root["subModel"] = json!("ollama-hosted");
            root["botPresets"][0]["subModel"] = json!("ollama-hosted");
        }
        let given: HashSet<String> = view["conversation"]["message"].as_array().unwrap().iter()
            .filter_map(|row| row["chatId"].as_str().map(str::to_owned)).collect();
        let (_directory, store) = stored_database(root);
        let page = Page::new(&store);
        *page.answers.lock().unwrap() = case["answers"].as_array().into_iter().flatten().map(|answer| answer.as_str().unwrap().to_owned()).collect();
        *page.during.lock().unwrap() = case["during"].as_str().map(str::to_owned);
        let mut capture = host();
        capture.cbs = Some(serde_json::from_value(json!({ "screenWidth": 1, "screenHeight": 1, "appVersion": "test", "language": "en",
            "browserLanguage": "en", "triggerId": case["action"].get("id").cloned().unwrap_or(Value::Null) })).unwrap());
        let before = seen(&lock(&store));
        let revision = lock(&store).revision().unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(60), page.press(&action(&case["action"]), capture)).await
            .unwrap_or_else(|_| panic!("{id} did not end: {:?}", page.replies.lock().unwrap()));
        if let Some(name) = case["decline"].as_str() {
            // TypeScript runs it on the unchanged conversation.
            assert_eq!((reply, seen(&lock(&store)), lock(&store).revision().unwrap()), (declined(name), before, revision), "{id}");
            continue;
        }
        let store = lock(&store);
        let saved = conversation(&store);
        let rows: Vec<Value> = saved["message"].as_array().unwrap().iter().map(|row| {
            let mut row = row.clone();
            if row["chatId"].as_str().is_some_and(|id| !given.contains(id)) { row["chatId"] = json!({ "new": true }); }
            row
        }).collect();
        let character = store.read_character("character", None).unwrap().unwrap().value;
        let root = store.read_root(None).unwrap().value;
        let records: serde_json::Map<String, Value> = ["name", "desc", "firstMessage", "backgroundHTML", "replaceGlobalNote", "globalLore"].iter()
            .map(|field| ((*field).to_owned(), character[*field].clone()))
            .chain([("personaPrompt".to_owned(), root["personas"][0]["personaPrompt"].clone())]).collect();
        let mut events = page.events.lock().unwrap().clone();
        if let Some(server) = &model {
            // The stored state of a request is the state its answer found.
            let requests: Vec<Value> = server.requests().iter().map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                json!(body["messages"].as_array().unwrap().iter().map(|message| json!({ "role": message["role"], "content": message["content"] })).collect::<Vec<_>>())
            }).collect();
            let recorded: Vec<Value> = result["events"].as_array().unwrap().iter().filter(|event| event["kind"] == "request")
                .map(|event| event["messages"].clone()).collect();
            assert_eq!(requests, recorded, "{id}");
            events = result["events"].as_array().unwrap().clone();
        }
        let actual = json!({ "outcome": outcome(&reply), "events": events, "rows": rows, "scriptstate": saved["scriptstate"], "note": saved["note"],
            "localLore": saved["localLore"], "records": records });
        for key in ["outcome", "events", "rows", "scriptstate", "note", "localLore", "records"] {
            if actual[key] != result[key] { different.push(format!("{id} {key}\n  actual   {}\n  expected {}", actual[key], result[key])); }
        }
    }
    assert!(different.is_empty(), "{} differences\n{}", different.len(), different.join("\n"));
}

/// Answers a case's model requests in order, a null reply as a provider error.
async fn model_server(case: &Value) -> Option<loopback::Server> {
    use loopback::{respond, serve, End};
    let replies = case["replies"].as_array()?.clone();
    Some(serve(move |_, _| replies.iter().map(|reply| match reply.as_str() {
        Some(text) => respond("200 OK", &[("Content-Type", "application/json")],
            vec![json!({ "message": { "content": text }, "done": true }).to_string().into_bytes()], End::Finish),
        None => respond("500 Internal Server Error", &[("Content-Type", "application/json")], vec![br#"{"error":"Synthetic failure."}"#.to_vec()], End::Finish),
    }).collect()).await)
}
