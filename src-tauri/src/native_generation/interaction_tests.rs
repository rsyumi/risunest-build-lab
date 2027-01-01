use super::*;
use crate::native_generation::host_port::HostExchange;
use crate::native_generation::ollama_transport_tests::generation::loopback;
use crate::native_generation::operation::{Owner, Start, Target as GenerationTarget};
use crate::native_script::input::{input_in, InputHost, InputPhase, InputPlugins, InputReply, InputRequest, Zone};
use crate::native_script::input_host::{exchange, shared, HostEnd};
use crate::persistent_store::generation::{test_rows::{add_unread, as_read, take_unread}, RowReads, ROW_READS};
use crate::persistent_store::{RootMutation, WorkingSetCommit};
use risunest_sync_wire::stamp::DecimalU64;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::mpsc;
use tokio::sync::oneshot;

const DOCUMENT: &str = "00000000-0000-0000-0000-000000000001";
const AGENT: &str = "Mozilla/5.0 (Synthetic) RisuNest-command-test";

type Store = Arc<Mutex<PersistentStore>>;

/// A test that starts a new document ends every run of the process, so it runs alone.
static DOCUMENTS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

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

/// Whether the script of a `later` change has stored that it waits.
fn waits(store: &PersistentStore) -> bool { conversation(store)["scriptstate"]["$waiting"] == "1" }

fn seen(store: &PersistentStore) -> Value {
    let conversation = conversation(store);
    json!({ "scriptstate": conversation.get("scriptstate").cloned().unwrap_or_else(|| json!({})),
        "rows": conversation["message"].as_array().unwrap().iter().map(|row| row["data"].clone()).collect::<Vec<_>>() })
}

/// Another writer's change of the conversation, such as an edit or a received sync.
fn change(store: &mut PersistentStore, during: &Value) {
    let Some(during) = during.as_str() else { return assign(store, during) };
    if during == "toggle" { return toggle(store); }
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
        "trim" => (splice(0, (rows.len() - 2) as i64, Vec::new()), Vec::new()),
        "variable" => (Vec::new(), vec![("shared".into(), ScriptVariable::Value(json!("theirs"))), ("other".into(), ScriptVariable::Value(json!("1")))]),
        "variable-again" => (Vec::new(), vec![("shared".into(), ScriptVariable::Value(json!("again")))]),
        other => panic!("unknown change {other}"),
    };
    let attempt = store.script_prepare(&target, &existence, Some(&fence), &BTreeMap::new(), &splices, &variables).unwrap().attempt.unwrap();
    assert!(matches!(store.waiting_for_admission(|store| store.script_issue(&attempt)).unwrap(), Resolution::Committed(_)));
}

/// Another writer's values for fields of the chat, the character and the persona, and for chat variables.
pub(in crate::native_generation) fn assign(store: &mut PersistentStore, fields: &Value) {
    let key = |parts: &[&str]| risunest_sync_wire::unit::UnitKey::new(parts).unwrap();
    let set = |parts: &[&str], value: &Value| if value.is_null() { UnitMutation::Delete { key: key(parts) } } else {
        UnitMutation::Set { key: key(parts), value: value.clone() }
    };
    let mut units = Vec::new();
    for (field, value) in fields["chat"].as_object().into_iter().flatten() { units.push(set(&["conversation", "character", "conversation", field], value)); }
    for (field, value) in fields["character"].as_object().into_iter().flatten() { units.push(set(&["character", "character", field], value)); }
    if fields["persona"].is_string() { units.push(set(&["persona", "persona-a", "personaPrompt"], &fields["persona"])); }
    if let Some(variables) = fields["variables"].as_object() {
        let mut state = conversation(store)["scriptstate"].clone();
        for (name, value) in variables { state[format!("${name}")] = value.clone(); }
        units.push(set(&["conversation", "character", "conversation", "scriptstate"], &state));
    }
    let commit = WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(units), ..Default::default() };
    // As the page's commit does, since the send can still be finishing the one that this change follows.
    store.waiting_for_admission(|store| store.commit(&commit)).unwrap();
}

/// The sidebar switches the toggle `go` on, in the chat when that keeps its toggles to itself.
pub(in crate::native_generation) fn toggle(store: &mut PersistentStore) {
    let on = json!({ "toggle_go": "1" });
    let mut commit = WorkingSetCommit { expected_revision: store.revision().unwrap(), ..Default::default() };
    if conversation(store)["useLocallySetGlobalVariables"] == true {
        let key = risunest_sync_wire::unit::UnitKey::new(&["conversation", "character", "conversation", "GLGlobalVariables"]).unwrap();
        commit.unit_mutations = Some(vec![UnitMutation::Set { key, value: on }]);
    } else {
        commit.root_mutations = Some(vec![RootMutation::Set { key: "globalChatVariables".into(), value: on }]);
    }
    store.waiting_for_admission(|store| store.commit(&commit)).unwrap();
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

/// Presses a button that waits for nothing, and stores its segments.
pub(in crate::native_generation) async fn press(store: &mut PersistentStore, name: &str) -> InteractionReply {
    let _documents = DOCUMENTS.read().await;
    let operation = uuid::Uuid::new_v4().to_string();
    let target = target(store);
    let mut ask = |step| {
        let request = InteractionRequest { operation: operation.clone(), character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            expected_revision: store.revision().unwrap(), library_identity: target.library_identity.clone(),
            binding_authority: target.binding_authority.clone(), step };
        store.waiting_for_admission(|store| interaction_in(store, request, |agent| Ok(Resources { host: OwnerHost::new(agent)?, cache: None,
            draws: Draws::Fresh, reads: Arc::new(|_| Err(StoreError::CommitBusy)) }))).unwrap()
    };
    let mut reply = ask(InteractionStep::Start { action: Action::Trigger { name: name.into(), id: None }, effective_preset_id: "preset-a".into(),
        user_agent: AGENT.into(), host: Box::new(host()) });
    loop {
        reply = match reply {
            InteractionReply::Pending | InteractionReply::Committed { end: None, .. } => status(&operation, None, Duration::from_secs(1)).await,
            InteractionReply::Ready { segment, .. } => ask(InteractionStep::Commit { segment }),
            reply => return reply,
        };
    }
}

/// The page's side of one press: it commits what the run hands over and answers its calls.
#[derive(Clone)]
struct Page {
    store: Store,
    operation: String,
    answers: Arc<Mutex<VecDeque<String>>>,
    during: Arc<Mutex<Option<Value>>>,
    /// `during` comes in a wait of the script that stored the variable `waiting`, not at its first dialog.
    later: bool,
    /// `during` comes in a loop of the script, which waits once before it.
    loops: bool,
    /// The script of a `later` change reads the store after a wait only once it gets a turn, which ends with the read, or once
    /// nobody is left to give one. So the change is never too late, however short the wait is.
    turns: Arc<Mutex<Option<mpsc::Receiver<oneshot::Sender<()>>>>>,
    /// What another writer stores right before the next commit.
    unread: Arc<Mutex<Option<Value>>>,
    events: Arc<Mutex<Vec<Value>>>,
    left: Arc<AtomicBool>,
    replies: Arc<Mutex<Vec<InteractionReply>>>,
    /// Every call is made twice, as after a lost reply.
    twice: bool,
    /// The next commit names the revision before the current one.
    behind: Arc<AtomicBool>,
    /// Another connection writes to the library during the next call.
    locked: Arc<AtomicBool>,
    /// The native send that runs beside the press.
    sending: Arc<Mutex<Option<Owner>>>,
    /// Answers the `request` calls of scripts.
    requests: Option<lua_admission::LuaRequest>,
}

impl Page {
    fn new(store: &Store) -> Self {
        crate::native_generation::commands::host_init(AGENT).unwrap();
        Self { store: Arc::clone(store), operation: uuid::Uuid::new_v4().to_string(), answers: Arc::default(), during: Arc::default(), later: false, loops: false, turns: Arc::default(), unread: Arc::default(),
            events: Arc::default(), left: Arc::default(), replies: Arc::default(), twice: false, behind: Arc::default(), locked: Arc::default(), sending: Arc::default(), requests: None }
    }

    fn call(&self, step: InteractionStep) -> StoreResult<InteractionReply> {
        let mut store = lock(&self.store);
        let target = target(&store);
        let commits = matches!(step, InteractionStep::Commit { .. });
        let behind = commits && self.behind.swap(false, Ordering::AcqRel);
        let request = InteractionRequest { operation: self.operation.clone(), character_id: target.character_id, conversation_id: target.conversation_id,
            expected_revision: store.revision().unwrap() - i64::from(behind), library_identity: target.library_identity, binding_authority: target.binding_authority, step };
        let reader = Mutex::new(store.open_native_job_store()?);
        let turns = Arc::clone(&self.turns);
        let reads: StoreReads = Arc::new(move |read| {
            let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
            let turn = turns.lock().unwrap().as_ref().filter(|_| waits(&reader)).and_then(|turns| turns.recv().ok());
            read(&reader);
            drop(turn);
            Ok(())
        });
        let writer = self.locked.swap(false, Ordering::AcqRel).then(|| {
            store.set_writer_wait(Duration::from_millis(20));
            let writer = rusqlite::Connection::open(store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE)).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            writer
        });
        let mut ask = |request| interaction_in(&mut store, request, |agent| {
            let mut host = OwnerHost::new(agent)?;
            host.lua_request = self.requests.clone();
            Ok(Resources { host, cache: None, draws: Draws::Fresh, reads: Arc::clone(&reads) })
        });
        let reply = ask(request.clone())?;
        drop(writer);
        if self.twice { assert_eq!(ask(request)?, reply); }
        Ok(reply)
    }

    fn start(&self, action: &Action, host: HostCapture) -> InteractionReply {
        self.call(InteractionStep::Start { action: action.clone(), effective_preset_id: "preset-a".into(), user_agent: AGENT.into(), host: Box::new(host) })
            .unwrap()
    }

    async fn status(&self, halt: Option<Halt>, wait: Duration) -> InteractionReply { status(&self.operation, halt, wait).await }

    /// Runs the press to its end. A press that fails or never ends leaves its run, so the next test gets the Lua engine.
    async fn press(&self, action: &Action, host: HostCapture) -> InteractionReply {
        struct Leave(String);
        impl Drop for Leave {
            fn drop(&mut self) { if let Some(run) = find(&self.0) { run.stop(); } }
        }
        let _leave = Leave(self.operation.clone());
        tokio::time::timeout(Duration::from_secs(60), self.follow(action, host)).await
            .unwrap_or_else(|_| panic!("{action:?} did not end: {:?}", self.replies.lock().unwrap()))
    }

    /// Starts the run and answers each of its replies as the client does.
    async fn follow(&self, action: &Action, host: HostCapture) -> InteractionReply {
        let pump = tokio::spawn(self.clone().serve());
        if self.later {
            let (turns, taken) = mpsc::channel();
            *self.turns.lock().unwrap() = Some(taken);
            tokio::spawn(self.clone().disturb_later(turns));
        }
        let this = self.clone();
        let action = action.clone();
        let mut reply = tokio::task::spawn_blocking(move || this.start(&action, host)).await.unwrap();
        loop {
            self.replies.lock().unwrap().push(reply.clone());
            reply = match reply {
                InteractionReply::Pending | InteractionReply::Committed { end: None, .. } => self.status(None, Duration::from_secs(1)).await,
                InteractionReply::Ready { .. } if self.left.load(Ordering::Acquire) => self.status(Some(Halt::Leave), Duration::ZERO).await,
                InteractionReply::Ready { segment, .. } => {
                    if let Some(unread) = self.unread.lock().unwrap().take() { change(&mut lock(&self.store), &unread); }
                    let this = self.clone();
                    tokio::task::spawn_blocking(move || this.call(InteractionStep::Commit { segment }).unwrap()).await.unwrap()
                }
                reply => { pump.await.unwrap(); return reply; }
            };
        }
    }

    /// Makes a change before the script gets past its wait, and a second one once the script has read the first.
    async fn disturb_later(self, turns: mpsc::Sender<oneshot::Sender<()>>) {
        let script_reads = || {
            let (turn, read) = oneshot::channel();
            let _ = turns.send(turn);
            async move { let _ = read.await; }
        };
        while !waits(&lock(&self.store)) { tokio::time::sleep(Duration::from_millis(5)).await; }
        if self.loops { script_reads().await; }
        let during = self.during.lock().unwrap().take().unwrap();
        if during == "stop" {
            self.status(Some(Halt::Stop), Duration::ZERO).await;
        } else if during == "variable-twice" {
            change(&mut lock(&self.store), &json!("variable"));
            script_reads().await;
            change(&mut lock(&self.store), &json!("variable-again"));
        } else if during["press"].is_object() {
            // The other writer is a script of the card.
            ended(&beside(&self.store, action(&during["press"])).await);
        } else {
            change(&mut lock(&self.store), &during);
            if during["then"].is_object() {
                script_reads().await;
                change(&mut lock(&self.store), &during["then"]);
            }
        }
    }

    async fn serve(self) {
        let mut answer = None;
        let mut holding = None;
        let part = |id: u64, opened: bool, text: String| serde_json::from_value(json!({ "id": id.to_string(), "index": 0, "last": true,
            "opened": opened, "text": text })).unwrap();
        loop {
            let reply = exchange(shared(), &self.operation, DOCUMENT, true, holding.map(DecimalU64), answer.take(), Some(200), None::<HostEnd>)
                .await.unwrap();
            holding = None;
            let reply = match reply { HostExchange::Closed => return, reply => serde_json::to_value(reply).unwrap() };
            if reply["state"] != "call" { continue; }
            let id: u64 = reply["id"].as_str().unwrap().parse().unwrap();
            // The page opens a dialog of Lua code, says so and answers it beside the later calls.
            let deferred = reply["call"]["deferred"] == true;
            if deferred {
                exchange(shared(), &self.operation, DOCUMENT, false, Some(DecimalU64(id)), Some(part(id, true, String::new())), None, None::<HostEnd>)
                    .await.unwrap();
            }
            let value = self.answer(&reply["call"]).to_string();
            if deferred {
                exchange(shared(), &self.operation, DOCUMENT, false, Some(DecimalU64(id)), Some(part(id, false, value)), None, None::<HostEnd>)
                    .await.unwrap();
                continue;
            }
            holding = Some(id);
            answer = Some(part(id, false, value));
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
        let during = self.during.lock().unwrap().take_if(|_| !self.later);
        match during.as_ref().map(|during| during.as_str().unwrap_or_default()) {
            None => {}
            Some("leave") => self.left.store(true, Ordering::Release),
            Some("reload") => reset(),
            Some("send") => {
                let Target { character_id, conversation_id, library_identity, binding_authority } = target(&store);
                let expected_revision = store.revision().unwrap();
                let ticket = store.generation_reserve(GenerationTarget { character_id, conversation_id, expected_revision, library_identity,
                    binding_authority }).unwrap();
                let Start::Started { owner, .. } = store.generation_start(&ticket).unwrap() else { panic!("the send did not start") };
                *self.sending.lock().unwrap() = Some(owner);
                self.behind.store(true, Ordering::Release);
            }
            Some("stop") => {
                let stopped = tokio::task::block_in_place(|| block_on(self.status(Some(Halt::Stop), Duration::ZERO)));
                assert_eq!(stopped, InteractionReply::Pending);
            }
            Some("trim-then-append") => {
                change(&mut store, &json!("trim"));
                *self.during.lock().unwrap() = Some(json!("append"));
            }
            Some(_) => change(&mut store, during.as_ref().unwrap()),
        }
        let answer = self.answers.lock().unwrap().pop_front().expect("an answer for each dialog");
        json!({ "ok": true, "value": if kind == "confirm" { json!(answer == "yes") } else { json!(answer) } })
    }
}

/// A press beside the one that waits.
fn beside(store: &Store, action: Action) -> std::pin::Pin<Box<dyn std::future::Future<Output = InteractionReply> + Send>> {
    let page = Page::new(store);
    Box::pin(async move { page.press(&action, host()).await })
}

fn action(value: &Value) -> Action {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    match value["kind"].as_str().unwrap() {
        "trigger" | "command" => Action::Trigger { name: text("name").unwrap(), id: text("id") },
        "button" => Action::Button { data: text("data").unwrap() },
        "form" => Action::Form { data: text("data").unwrap(), meta: value["meta"].to_string() },
        "input" => Action::Input { text: text("text").unwrap() },
        other => panic!("unknown action {other}"),
    }
}

fn ended(reply: &InteractionReply) -> &End {
    match reply {
        InteractionReply::Done { end } | InteractionReply::Committed { end: Some(end), .. } => end,
        reply => panic!("the run did not end: {reply:?}"),
    }
}

fn outcome(end: &End) -> Value {
    if let Some(name) = &end.failed { return json!({ "failed": name }); }
    if let Some(error) = &end.error { return json!({ "error": error }); }
    json!(if end.stopped { "stopped" } else if end.ran { "ran" } else { "nothing" })
}

/// The rest of a composer send's input stage over the text its scripts left, as the page asks for it.
fn send_input(store: &mut PersistentStore, text: &str) -> InputReply {
    let target = target(store);
    let request = InputRequest { request_id: uuid::Uuid::new_v4().to_string(), character_id: target.character_id, conversation_id: target.conversation_id,
        expected_revision: store.revision().unwrap(), library_identity: target.library_identity, binding_authority: target.binding_authority,
        effective_preset_id: "preset-a".into(), text: text.into(), history_window: None, phase: InputPhase::Chained, resolve_only: false,
        host: InputHost { time_zone: Zone { transitions: vec![(0, 0)], end: 8_640_000_000_000_000 }, cbs: None, regex_excluded: false,
            plugins: InputPlugins { settled: true, edit_input: 0, provider: None } } };
    input_in(store, &request, OsEntropy, Arc::new(risunest_ir::clock::Fixed(1_765_000_000_123.0)), &mut || uuid::Uuid::new_v4().to_string(),
        Arc::new(AtomicBool::new(false))).unwrap()
}

/// The redraws of a run, as the oracle records them.
fn redrawn(end: &End) -> Value {
    let rows: std::collections::BTreeSet<_> = end.redraw.iter().flatten()
        .map(|row| row.as_str().map_or_else(|| row.to_string(), str::to_owned)).collect();
    json!({ "all": end.redraw.contains(&None), "rows": rows })
}

/// The recorded cases with what TypeScript stored, showed and returned for each.
struct Oracle { cases: Value, expected: Value }

impl Oracle {
    fn read() -> Self {
        use sha2::{Digest, Sha256};
        let cases = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/interaction/run.cases.json"));
        let expected: Value = serde_json::from_slice(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),
            "/../tests/fixtures/rust-core/interaction/run.expected.json"))).unwrap();
        let digest: String = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(expected["fixtureSha256"].as_str(), Some(digest.as_str()), "the expected file is stale");
        let cases: Value = serde_json::from_slice(cases).unwrap();
        assert_eq!(cases["cases"].as_array().unwrap().len(), expected["cases"].as_array().unwrap().len());
        Self { cases, expected }
    }

    fn cases(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.cases["cases"].as_array().unwrap().iter().zip(self.expected["cases"].as_array().unwrap()).map(|(case, recorded)| {
            assert_eq!(recorded["id"], case["id"]);
            (case, &recorded["result"])
        })
    }

    fn find(&self, id: &str) -> (&Value, &Value) { self.cases().find(|(case, _)| case["id"] == id).unwrap() }

    /// The database TypeScript ran the case in.
    fn database(&self, result: &Value) -> Value {
        let view = &result["database"];
        let mut root = view.get("root").cloned().unwrap_or_else(|| {
            let mut root = self.expected["cases"][0]["result"]["database"]["root"].clone();
            for (key, value) in view["rootChanges"]["set"].as_object().unwrap() { root[key] = value.clone(); }
            for key in view["rootChanges"]["removed"].as_array().unwrap() { root.as_object_mut().unwrap().remove(key.as_str().unwrap()); }
            root
        });
        let mut character = view["character"].clone();
        character["chats"] = json!([view["conversation"]]);
        root["characters"] = json!([character]);
        root["botPresets"] = json!([view["preset"]]);
        root
    }
}

/// A case's press on a page that answers its dialogs.
fn page(store: &Store, case: &Value) -> (Page, Action, HostCapture) {
    let mut page = Page::new(store);
    page.later = case["later"] == true;
    page.loops = case["id"].as_str().unwrap().contains("-loop");
    *page.answers.lock().unwrap() = case["answers"].as_array().into_iter().flatten().map(|answer| answer.as_str().unwrap().to_owned()).collect();
    *page.during.lock().unwrap() = Some(case["during"].clone()).filter(|during| !during.is_null());
    let mut capture = host();
    capture.cbs = Some(serde_json::from_value(json!({ "screenWidth": 1, "screenHeight": 1, "appVersion": "test", "language": "en",
        "browserLanguage": "en", "triggerId": case["action"].get("id").cloned().unwrap_or(Value::Null) })).unwrap());
    (page, action(&case["action"]), capture)
}

/// The rows of a conversation with the IDs of the messages a run added taken out.
fn rows(saved: &Value, given: &Value) -> Vec<Value> {
    let given: HashSet<&str> = given["message"].as_array().unwrap().iter().filter_map(|row| row["chatId"].as_str()).collect();
    saved["message"].as_array().unwrap().iter().map(|row| {
        let mut row = row.clone();
        if row["chatId"].as_str().is_some_and(|id| !given.contains(id)) { row["chatId"] = json!({ "new": true }); }
        row
    }).collect()
}

/// `value` without the fields a run may write.
fn others(value: &Value, written: &[&str]) -> Value {
    let mut value = value.clone();
    for field in written { value.as_object_mut().unwrap().remove(*field); }
    value
}

const RECORDS: [&str; 6] = ["name", "desc", "firstMessage", "backgroundHTML", "replaceGlobalNote", "globalLore"];

/// The committed oracle (`benchmarks/rust-core-oracles/interaction.oracle.test.ts`): each press stores what TypeScript
/// stored, asks the same questions over the same stored conversation and ends the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_press_does_what_the_typescript_press_did() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let mut different = Vec::new();
    for (case, result) in oracle.cases() {
        let id = case["id"].as_str().unwrap();
        let mut root = oracle.database(result);
        let model = model_server(case).await;
        if let Some(server) = &model {
            root["ollamaURL"] = json!(server.origin);
            root["requestRetrys"] = json!(0);
            root["subModel"] = json!("ollama-hosted");
            root["botPresets"][0]["subModel"] = json!("ollama-hosted");
        }
        if !prepare::cbs_stored_rows(&root.to_string()) { add_unread(&mut root["characters"][0]["chats"][0]["message"]); }
        let (_directory, store) = stored_database(root);
        let read = |store: &PersistentStore| (store.read_character("character", None).unwrap().unwrap().value, conversation(store));
        let (character_before, mut before) = read(&lock(&store));
        let (page, action, capture) = page(&store, case);
        let reply = page.press(&action, capture).await;
        let mut store = lock(&store);
        if let InteractionReply::Done { end } | InteractionReply::Committed { end: Some(end), .. } = &reply {
            if let Some(text) = end.text.as_ref().filter(|_| case["during"] != "stop") {
                assert!(matches!(send_input(&mut store, text), InputReply::Committed { .. }), "{id}");
            }
        }
        let (character, mut saved) = read(&store);
        if before["message"][0].get("imported").is_some() { take_unread(&mut saved["message"], &before["message"]); }
        assert_eq!(others(&character, &RECORDS), others(&character_before, &RECORDS), "{id}");
        let chat = ["message", "scriptstate", "note", "authorNotePreset", "localLore"];
        // The switch of the sidebar stays as it was put.
        if case["during"] == "toggle" && before.get("GLGlobalVariables").is_some() { before["GLGlobalVariables"] = json!({ "toggle_go": "1" }); }
        assert_eq!(others(&saved, &chat), others(&before, &chat), "{id}");
        let root = store.read_root(None).unwrap().value;
        let records: serde_json::Map<String, Value> = RECORDS.iter()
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
        let (InteractionReply::Done { end } | InteractionReply::Committed { end: Some(end), .. }) = &reply else {
            different.push(format!("{id} {reply:?}"));
            continue;
        };
        // The page shows it once the run has ended.
        for error in &end.listener_notice.errors { let message = &error.message; events.push(json!({ "kind": "dialog", "type": "error", "msg": format!("Lua (editInput)\n{message}") })); }
        let actual = json!({ "redraw": redrawn(end), "outcome": outcome(end), "events": events, "rows": rows(&saved, &before), "scriptstate": saved["scriptstate"], "note": saved["note"],
            "notePreset": saved["authorNotePreset"], "localLore": saved["localLore"], "records": records });
        let mut result = result.clone();
        // Of the lorebooks and notes that the run and another writer changed, TypeScript stores one: that of an editor of the
        // page, which stops the run, or the run's over that of another script. The native lorebook takes the entries of both.
        let own_lore = |result: &mut Value, comments: &[&str]| {
            let lore = comments.iter().map(|comment| json!({ "alwaysActive": false, "comment": comment, "content": "mine", "insertorder": 100,
                "key": "", "mode": "normal", "secondkey": "", "selective": false, "useRegex": false }));
            result["localLore"].as_array_mut().unwrap().extend(lore);
        };
        match id {
            "others-lore-own" => { result["outcome"] = json!("ran"); own_lore(&mut result, &["First", "Second"]); }
            "others-note-own" | "others-note-same" => result["outcome"] = json!("ran"),
            "others-lore-pressed-own" => {
                let mut theirs = result["localLore"][1].clone();
                theirs["comment"] = json!("Theirs");
                theirs["content"] = json!("theirs");
                result["localLore"].as_array_mut().unwrap().insert(1, theirs);
            }
            _ => {}
        }
        let during = case["during"].as_str();
        if case["action"]["kind"] == "input" && (matches!(during, Some("append" | "edit-other" | "insert-before" | "remove-edited")) || case["during"].is_object()) {
            // TypeScript drops the send of a trigger that edits the chat another writer changed. The native one goes on.
            let sent = json!({ "role": "user", "data": end.text.as_deref().unwrap_or("Hello"), "time": 1_765_000_000_123_i64, "name": null,
                "chatId": { "new": true } });
            let rows = result["rows"].as_array_mut().unwrap();
            if !rows.contains(&sent) { rows.push(sent); }
        }
        // V8 words the reason after a pattern, and other engines word it differently.
        let pattern = result["outcome"]["error"].as_str().filter(|error| error.starts_with("Invalid regular expression: "))
            .and_then(|error| error.rsplit_once(": ")).map(|(error, _)| error.to_owned());
        if let Some(error) = pattern { result["outcome"]["error"] = json!(error); }
        for key in ["redraw", "outcome", "events", "rows", "scriptstate", "note", "notePreset", "localLore", "records"] {
            if actual[key] != result[key] { different.push(format!("{id} {key}\n  actual   {}\n  expected {}", actual[key], result[key])); }
        }
    }
    assert!(different.is_empty(), "{} differences\n{}", different.len(), different.join("\n"));
}

/// A chat that a run can start on stays within the limit after a wait.
#[test]
fn messages_that_others_changed_are_read_like_those_of_the_start() {
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    add_unread(&mut root["characters"][0]["chats"][0]["message"]);
    let (_directory, store) = stored_database(root);
    let mut store = lock(&store);
    let target = target(&store);
    let started = store.script_read_view(&target).unwrap();
    let (revision, existence, fence) = (started.revision, started.existence.clone(), started.messages.clone());
    started.close().unwrap();
    change(&mut store, &json!("append"));
    let stored_rows = conversation(&store)["message"].as_array().unwrap().clone();
    let fresh = stored_since(&store, &target, &existence, revision, Some(&fence), &[]).unwrap().unwrap();
    let observed = fresh.messages.unwrap().prefix;
    let b = Budget::new(prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
    let source = observed.source(&[], &b).unwrap();
    let projected = as_read(&stored_rows, 0);
    assert_eq!(source.len(), stored_rows.len());
    for (index, row) in stored_rows.iter().enumerate() {
        assert_eq!(&*observed.row(index).unwrap(), &projected[index]);
        assert_eq!(stored(&source.read(index, risunest_ir::history::Projection::Full, &b).unwrap()).as_ref(), Some(row));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_trigger_can_read_and_edit_older_rows_without_lua() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    root["enabledModules"] = json!([]);
    let character = &mut root["characters"][0];
    character["chats"][0]["message"] = json!([
        {"role":"char","chatId":"first","data":"before","plugin":{"keep":true}},
        {"role":"user","chatId":"last","data":"recent"}
    ]);
    character["triggerscript"] = json!([{"type":"manual","comment":"test","conditions":[],"effect":[
        {"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"first","indent":0},
        {"type":"modifychat","index":"0","value":"changed"},
        {"type":"setvar","operator":"=","var":"result","value":"{{previous_chat_log::0}}"}
    ]}]);
    let (_directory, store) = stored_database(root);
    let reply = Page::new(&store).press(&Action::Trigger { name: "test".into(), id: None }, host()).await;
    assert_eq!(outcome(ended(&reply)), "ran", "{reply:?}");
    let saved = conversation(&lock(&store));
    assert_eq!(saved["scriptstate"]["$first"], "before");
    assert_eq!(saved["scriptstate"]["$result"], "changed");
    assert_eq!(saved["message"][0], json!({"role":"char","chatId":"first","data":"changed","plugin":{"keep":true}}));
    assert_eq!(saved["message"][1]["data"], "recent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_press_expands_lore_with_earlier_messages() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    root["enabledModules"] = json!([]);
    let character = &mut root["characters"][0];
    character["globalLore"] = json!([{ "comment": "reply", "content": "{{lastcharmessage}}" }]);
    character["chats"][0]["message"] = json!([
        { "role": "char", "chatId": "first", "data": "Earlier reply" },
        { "role": "user", "chatId": "last", "data": "Last question" }
    ]);
    character["triggerscript"] = json!([{ "type": "start", "conditions": [], "effect": [{ "type": "triggerlua", "code":
        "function act(id)
            local lore = getLoreBooks(id, 'reply')[1].content
            local first = cbs('{{previous_' .. 'chat_log::0}}')
            setChat(id, 0, 'changed')
            setChatVar(id, 'result', lore .. '|' .. first .. '|' .. cbs('{{previouschatlog::0}}'))
        end
        onButtonClick = act
        onFormSubmit = act
        onInput = act" }] }]);
    for action in [Action::Button { data: "go".into() }, Action::Form { data: "go".into(), meta: "{}".into() },
        Action::Trigger { name: "act".into(), id: None }, Action::Input { text: "go".into() }] {
        let (_directory, store) = stored_database(root.clone());
        let reply = Page::new(&store).press(&action, host()).await;
        let saved = seen(&lock(&store));
        assert_eq!(saved["scriptstate"]["$result"], "Earlier reply|Earlier reply|changed", "{reply:?}");
        assert_eq!(saved["rows"], json!(["changed", "Last question"]));
    }
}

/// A script ends at a message that cannot be read, with what it wrote before and an error that the user sees. Effects
/// that need the message end the run, which then stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_that_cannot_be_read_ends_the_press_that_reads_it() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    root["enabledModules"] = json!([]);
    root["characters"][0]["chats"][0]["message"] = json!([
        { "role": "char", "chatId": "first", "data": "Earlier reply" },
        { "role": "user", "chatId": "last", "data": "Last question" }
    ]);
    let script = |read: &str| json!([{ "type": "triggerlua", "code": format!("function act(id)
            setChatVar(id, 'before', 'kept')
            pcall(function() {read} end)
            setChatVar(id, 'after', 'lost')
        end
        onButtonClick = act
        onFormSubmit = act
        onInput = act") }]);
    let set = |name: &str| json!({ "type": "setvar", "operator": "=", "var": name, "value": "kept" });
    let trigger = Action::Trigger { name: "act".into(), id: None };
    let mut ends = Vec::new();
    for (kind, effects, action) in [
        ("start", script("getChatData(id, 0)"), Action::Button { data: "go".into() }),
        ("start", script("getFullChat(id)"), Action::Form { data: "go".into(), meta: "{}".into() }),
        ("start", script("cbs('{{previous_chat_log::0}}')"), trigger.clone()),
        ("start", script("setChat(id, 0, 'changed')"), Action::Input { text: "go".into() }),
        ("manual", json!([set("before"), { "type": "v2GetMessageAtIndex", "index": "0", "indexType": "value", "outputVar": "read", "indent": 0 }, set("after")]), trigger.clone()),
        ("manual", json!([set("before"), { "type": "setvar", "operator": "=", "var": "read", "value": "{{previous_chat_log::0}}" }, set("after")]), trigger),
    ] {
        root["characters"][0]["triggerscript"] = json!([{ "type": kind, "comment": "act", "conditions": [], "effect": effects }]);
        let (_directory, store) = stored_database(root.clone());
        let database = lock(&store).repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE);
        ROW_READS.lock().unwrap().insert(database.clone(), RowReads { refused: Some(0), ..Default::default() });
        let page = Page::new(&store);
        let reply = json!(page.press(&action, host()).await);
        ROW_READS.lock().unwrap().remove(&database);
        let saved = seen(&lock(&store));
        assert_eq!(saved["rows"], json!(["Earlier reply", "Last question"]));
        let shown = page.events.lock().unwrap().iter().any(|event| event.to_string().contains("a message of the chat cannot be read"));
        ends.push(json!([reply["kind"], reply["name"], shown, saved["scriptstate"]["$before"], saved["scriptstate"]["$after"]]));
    }
    let (script, effects) = (json!(["committed", null, true, "kept", null]), json!(["declined", "invalid.history-gap", false, null, null]));
    assert_eq!(ends, [&script, &script, &script, &script, &effects, &effects].map(Value::clone));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_press_follows_a_shrink_then_an_append_once() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    root["enabledModules"] = json!([]);
    let character = &mut root["characters"][0];
    character["chats"][0]["message"] = Value::Array((0..200).map(|i| json!({
        "role":"user","data":format!("row{i}"),"chatId":format!("id{i}"),"extra":i
    })).collect());
    character["triggerscript"] = json!([{"type":"start","conditions":[],"effect":[{"type":"triggerlua","code":"
        onButtonClick = async(function(id)
            local first = getChatData(id, 0)
            setChat(id, 198, 'edited')
            alertInput(id, 'Shrink'):await()
            local middle = cbs('{{previous_' .. 'chat_log::0}}')
            setChat(id, -1, 'tail')
            alertInput(id, 'Append'):await()
            setChatVar(id, 'result', table.concat({first, middle, getChatData(id, 0), getChatData(id, 1), getChatData(id, -1)}, '|'))
        end)"
    }]}]);
    let (_directory, store) = stored_database(root);
    let page = Page::new(&store);
    *page.during.lock().unwrap() = Some(json!("trim-then-append"));
    page.answers.lock().unwrap().extend(["yes".to_owned(), "yes".to_owned()]);
    let reply = page.press(&Action::Button { data: "next".into() }, host()).await;
    assert_eq!(outcome(ended(&reply)), "ran", "{reply:?}");
    assert_eq!(page.events.lock().unwrap().len(), 2);
    let saved = conversation(&lock(&store));
    assert_eq!(saved["scriptstate"]["$result"], "row0|edited|edited|tail|Added meanwhile.");
    assert_eq!(saved["message"], json!([
        {"role":"user","data":"edited","chatId":"id198","extra":198},
        {"role":"user","data":"tail","chatId":"id199","extra":199},
        {"role":"user","data":"Added meanwhile.","chatId":"message-other"}
    ]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_only_press_follows_an_insert_before_the_last_message() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    root["enabledModules"] = json!([]);
    root["characters"][0]["chats"][0]["message"] = json!([
        { "role": "user", "chatId": "first", "data": "First" },
        { "role": "char", "chatId": "last", "data": "Last" }
    ]);
    root["characters"][0]["triggerscript"] = json!([{ "type": "start", "conditions": [], "effect": [{ "type": "triggerlua", "code":
        "onButtonClick = async(function(id)
            local before = getChat(id, 0).data
            alertInput(id, 'Continue?'):await()
            local rows = getFullChat(id)
            setChatVar(id, 'result', table.concat({before, math.floor(getChatLength(id)), getChatData(id, 0), rows[2].data, rows[3].data}, '|'))
        end)" }] }]);
    let (_directory, store) = stored_database(root);
    let page = Page::new(&store);
    *page.during.lock().unwrap() = Some(json!("insert-before"));
    page.answers.lock().unwrap().push_back("yes".to_owned());
    let action = Action::Button { data: "next".into() };
    let reply = page.press(&action, host()).await;
    assert_eq!(outcome(ended(&reply)), "ran", "{reply:?}");
    let saved = seen(&lock(&store));
    assert_eq!(saved["scriptstate"]["$result"], "First|3|Inserted meanwhile.|First|Last");
    assert_eq!(saved["rows"], json!(["Inserted meanwhile.", "First", "Last"]));
}

/// Presses `id` and checks that the store ends as TypeScript left it.
async fn replayed(oracle: &Oracle, id: &str, change: impl FnOnce(&mut Page)) -> Vec<InteractionReply> {
    let (case, result) = oracle.find(id);
    let (_directory, store) = stored_database(oracle.database(result));
    let before = conversation(&lock(&store));
    let (mut page, action, capture) = page(&store, case);
    change(&mut page);
    let reply = page.press(&action, capture).await;
    let saved = conversation(&lock(&store));
    assert_eq!((outcome(ended(&reply)), json!(rows(&saved, &before)), &saved["scriptstate"]),
        (result["outcome"].clone(), result["rows"].clone(), &result["scriptstate"]), "{id}");
    let replies = page.replies.lock().unwrap().clone();
    replies
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_asked_again_after_a_lost_reply_stores_nothing_twice() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    for id in ["trigger-chat-edits", "button-dialogs", "during-append"] { replayed(&oracle, id, |page| page.twice = true).await; }
}

/// The page repeats what a busy store refused, so the lock of another writer may not end the press.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_press_is_stored_after_another_writer_held_the_library() {
    let _documents = DOCUMENTS.read().await;
    let replies = replayed(&Oracle::read(), "trigger-chat-edits", |page| page.locked.store(true, Ordering::Release)).await;
    assert_eq!(replies.iter().filter(|reply| matches!(reply, InteractionReply::Ready { reason: Some(reason), .. } if reason == "busy")).count(), 1);
}

/// A send that starts during a dialog goes on beside the press, and its commits move the revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_press_is_stored_while_a_send_runs() {
    let _documents = DOCUMENTS.read().await;
    let sending = Arc::new(Mutex::new(None));
    let replies = replayed(&Oracle::read(), "button-dialogs", |page| {
        *page.during.lock().unwrap() = Some("send".into());
        page.sending = Arc::clone(&sending);
    }).await;
    let refused: Vec<_> = replies.iter().filter_map(|reply| match reply {
        InteractionReply::Ready { reason: Some(reason), .. } => Some(reason.as_str()),
        _ => None,
    }).collect();
    assert_eq!(refused, ["revision"]);
    assert!(sending.lock().unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_document_ends_a_run_with_only_what_it_stored_before_the_dialog() {
    let _documents = DOCUMENTS.write().await;
    let oracle = Oracle::read();
    let (case, result) = oracle.find("button-dialogs");
    let (_directory, store) = stored_database(oracle.database(result));
    let (page, action, capture) = page(&store, case);
    *page.during.lock().unwrap() = Some("reload".into());
    // A call that already waits learns that the run was left, and a later one no longer finds it.
    let reply = page.press(&action, capture).await;
    assert!(reply == InteractionReply::Done { end: End::stopped() } || reply == stale("operation"), "{reply:?}");
    assert_eq!(page.status(None, Duration::ZERO).await, stale("operation"));
    let asked = result["events"].as_array().unwrap().iter().find(|event| event["type"] == "input").unwrap();
    assert_eq!(seen(&lock(&store)), asked["stored"]);
    assert_eq!(page.call(InteractionStep::Commit { segment: 2 }).unwrap(), stale("operation"));
}

/// The schema and a request trigger read the variable that the trigger or the script has just written, and the messages
/// as they are stored during the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_requests_of_a_press_read_what_it_has_written() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    for id in ["trigger-model", "button-model"] {
        let (case, result) = oracle.find(id);
        let server = model_server(case).await.unwrap();
        let mut root = oracle.database(result);
        let settings = json!({ "requestRetrys": 0, "aiModel": "reverse_proxy", "subModel": "reverse_proxy", "customAPIFormat": 0,
            "customProxyRequestModel": "synthetic", "forceReplaceUrl": format!("{}/v1/chat/completions", server.origin),
            "autofillRequestUrl": false, "jsonSchemaEnabled": true, "jsonSchema": "interface Reply {\n    {{getvar::topic}}: string;\n}" });
        for (key, value) in settings.as_object().unwrap() {
            root[key] = value.clone();
            root["botPresets"][0][key] = value.clone();
        }
        root["characters"][0]["triggerscript"].as_array_mut().unwrap().push(json!({ "comment": "", "type": "request", "conditions": [], "effect": [
            { "type": "v2SetRequestState", "index": "0", "indexType": "value", "value": "{{getvar::topic}}|{{lastmessage}}|{{triggerid}}", "valueType": "value", "indent": 0 },
        ] }));
        let (_directory, store) = stored_database(root);
        let (page, action, capture) = page(&store, case);
        let reply = page.press(&action, capture).await;
        let pressed = case["action"]["id"].as_str().unwrap_or("null");
        let read: Vec<Value> = result["events"].as_array().unwrap().iter().filter(|event| event["kind"] == "request").map(|event| {
            let stored = &event["stored"];
            json!(format!("{}|{}|{pressed}", stored["scriptstate"]["$topic"].as_str().unwrap(), stored["rows"].as_array().unwrap().last().unwrap().as_str().unwrap()))
        }).collect();
        let sent: Vec<Value> = server.requests().iter().map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["messages"][0]["content"].clone()
        }).collect();
        assert_eq!(sent, read, "{id}: {reply:?}");
        let schemas: Vec<Value> = server.requests().iter().map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["response_format"]["json_schema"]["schema"]["properties"].clone()
        }).collect();
        assert_eq!(schemas, vec![json!({ "tea": { "type": "string" } }); 2], "{id}: {reply:?}");
        assert_eq!(conversation(&lock(&store))["scriptstate"]["$topic"], "tea", "{id}");
    }
}

/// A listener that fails or runs too long leaves the text to the next one, and the page learns of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_input_listener_is_reported_and_the_next_one_runs() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let (case, result) = oracle.find("input-dialogs");
    let mut database = oracle.database(result);
    let script = |code: &str| json!({ "comment": "", "type": "start", "conditions": [], "effect": [{ "type": "triggerlua", "code": code }] });
    database["characters"][0]["triggerscript"] = json!([
        script("listenEdit('editInput', function(id, text) alertNormal(id, text)\nerror('edit boom') end)"),
        script("listenEdit('editInput', function(id, text) return text .. ' [next]' end)"),
    ]);
    let module = script("listenEdit('editInput', function() error('module boom') end)");
    database["modules"] = json!([{ "id": "failing", "name": "Synthetic module", "trigger": [module] }]);
    database["enabledModules"] = json!(["failing"]);
    let name = database["characters"][0]["name"].clone();
    let (_directory, store) = stored_database(database);
    let (page, _, capture) = page(&store, case);
    let reply = page.press(&Action::Input { text: "Hello".into() }, capture).await;
    let end = ended(&reply);
    assert_eq!((end.text.as_deref(), end.timed_out, end.stopped), (Some("Hello [next]"), false, false));
    assert_eq!(json!(end.listener_notice), json!({ "errors": [{ "script": name, "message": "[string \"...\"]:2: edit boom" },
        { "script": "Synthetic module", "message": "[string \"...\"]:1: module boom" }] }));
    assert_eq!(json!(*page.events.lock().unwrap()), json!([{ "kind": "dialog", "type": "normal", "msg": "Hello" }]));
}

/// A press reads what somebody else stored during its request, and a value stored after that read stays over its own. The
/// lorebook takes its entries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_press_writes_only_over_values_it_has_read() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let (_, result) = oracle.find("others-lore-dialog");
    let fields = |text: &str| json!({ "chat": { "localLore": [{ "comment": text, "content": text }], "note": text },
        "character": { "name": text, "desc": text, "replaceGlobalNote": text }, "persona": text });
    for (unread, expected) in [(None, "Mine"), (Some(fields("Later")), "Later")] {
        let mut database = oracle.database(result);
        database["characters"][0]["lowLevelAccess"] = json!(true);
        let set = |kind: &str| json!({ "type": kind, "value": "Mine", "valueType": "value", "indent": 0 });
        database["characters"][0]["triggerscript"] = json!([{ "comment": "press", "type": "manual", "conditions": [], "effect": [
            { "type": "triggerlua", "code": "press = async(function(id) request(id, 'https://example.com/'):await() \
                setChatVar(id, 'read', table.concat({ getName(id), getDescription(id), getPersonaDescription(id), getAuthorsNote(id), #getLoreBooks(id, 'Theirs') }, ' ')) \
                setName(id, 'Mine') upsertLocalLoreBook(id, 'Mine', 'Mine', {}) end)" },
            set("v2SetAuthorNote"), set("v2SetPersonaDesc"), set("v2SetCharacterDesc"), set("v2SetReplaceGlobalNote"),
        ] }]);
        let (_directory, store) = stored_database(database);
        let mut page = Page::new(&store);
        let (writes, theirs) = (Arc::clone(&store), fields("Theirs"));
        page.requests = Some(Arc::new(move |_| {
            assign(&mut lock(&writes), &theirs);
            Box::pin(std::future::ready("{}".to_owned()))
        }));
        let held = if unread.is_some() { "Later" } else { "Theirs" };
        *page.unread.lock().unwrap() = unread;
        let reply = page.press(&Action::Trigger { name: "press".into(), id: None }, host()).await;
        assert_eq!(outcome(ended(&reply)), "ran", "{expected}");
        let store = lock(&store);
        let (chat, character) = (conversation(&store), store.read_character("character", None).unwrap().unwrap().value);
        assert_eq!(chat["scriptstate"]["$read"], "Theirs Theirs Theirs Theirs 1", "{expected}");
        let lore: Vec<_> = chat["localLore"].as_array().unwrap().iter().map(|entry| entry["comment"].as_str().unwrap()).collect();
        assert_eq!(lore, [held, "Mine"]);
        let persona = store.read_root(None).unwrap().value["personas"][0]["personaPrompt"].clone();
        assert_eq!([&chat["note"], &character["desc"], &character["replaceGlobalNote"], &persona], [expected; 4]);
        // TypeScript refuses the name that a script sets once it is no longer the one of the script's start.
        assert_eq!(character["name"], held);
    }
}

/// A model that cannot be asked fails its call, after the script has already used another service, and the script goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_that_cannot_be_asked_fails_only_its_call() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let (case, result) = oracle.find("button-model");
    let mut database = oracle.database(result);
    for settings in ["", "/botPresets/0"] { database.pointer_mut(settings).unwrap()["banCharacterset"] = json!(["NotAScript"]); }
    database["characters"][0]["triggerscript"] = json!([{ "comment": "", "type": "start", "conditions": [], "effect": [{ "type": "triggerlua", "code":
        "onButtonClick = async(function(id)
            setChatVar(id, 'answer', json.decode(request(id, 'https://example.com/'):await()).data)
            local reply = LLM(id, { { role = 'user', content = 'Tea?' } })
            setChatVar(id, 'model', tostring(reply.success) .. ':' .. reply.result)
        end)" }] }]);
    let (_directory, store) = stored_database(database);
    let (mut page, action, capture) = page(&store, case);
    page.requests = Some(Arc::new(|_| Box::pin(std::future::ready(r#"{"status":200,"data":"paid"}"#.to_owned()))));
    let reply = page.press(&action, capture).await;
    assert_eq!(outcome(ended(&reply)), "ran", "{reply:?}");
    let state = conversation(&lock(&store))["scriptstate"].clone();
    assert_eq!((&state["$answer"], &state["$model"]), (&json!("paid"), &json!("false:Error: cannot be read (banCharacterset)")), "{state}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trigger_search_past_a_limit_is_reported_and_the_trigger_goes_on() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let (case, result) = oracle.find("input-dialogs");
    let mut database = oracle.database(result);
    database["characters"][0]["triggerscript"] = json!([{ "comment": "", "type": "input", "conditions": [], "effect": [
        { "type": "v2RegexTest", "valueType": "value", "value": format!("{}!", "a".repeat(3000)), "regexType": "value",
            "regex": crate::native_generation::stuck_pattern(), "flagsType": "value", "flags": "", "outputVar": "found", "indent": 0 },
    ] }]);
    let (_directory, store) = stored_database(database);
    let (page, _, capture) = page(&store, case);
    let reply = page.press(&Action::Input { text: "Hello".into() }, capture).await;
    let end = ended(&reply);
    assert_eq!((end.text.as_deref(), end.regex_timed_out, &end.error, &end.failed), (Some("Hello"), true, &None, &None));
    assert_eq!(conversation(&lock(&store))["scriptstate"]["$found"], "0");
}

/// A press that ends without a word of a stopped search leaves it to the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_stopped_in_a_press_that_was_left_is_reported_by_the_next_press() {
    use crate::{native_generation::stopped_search, render_display_regex::run_limits};
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let (case, result) = oracle.find("during-leave");
    let expected = [("stopped", false), ("ran", true), ("ran", false)].map(|(end, told)| (json!(end), told));
    let mut seen = Vec::new();
    // A page that another test loads in between empties the memory.
    for attempt in 0..3 {
        let pattern = format!("(?=a)a|#press {attempt}");
        let mut database = oracle.database(result);
        let mut triggers = case["character"]["triggerscript"].clone();
        triggers[0]["effect"].as_array_mut().unwrap().insert(0, json!({ "type": "v2RegexTest", "valueType": "value", "value": "ab", "regexType": "value",
            "regex": pattern, "flagsType": "value", "flags": "", "outputVar": "found", "indent": 0 }));
        database["characters"][0]["triggerscript"] = triggers;
        let (_directory, store) = stored_database(database);
        stopped_search::pattern(run_limits(None), &pattern, "", "ab", 0);
        let mut presses = Vec::new();
        for leaves in [true, false, false] {
            let (page, action, capture) = page(&store, case);
            if !leaves { *page.during.lock().unwrap() = None; }
            let reply = page.press(&action, capture).await;
            presses.push((outcome(ended(&reply)), ended(&reply).regex_timed_out));
        }
        if presses == expected { return; }
        seen.push(presses);
    }
    panic!("{seen:?}");
}

/// Stop during a dialog of a script lets it go on until its next call that can cost money, which is not made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_sends_no_request_after_stop() {
    let _documents = DOCUMENTS.read().await;
    let oracle = Oracle::read();
    let (case, result) = oracle.find("input-dialogs");
    for (during, sent, variables) in [
        (None, 1, json!({ "$kept": "stored", "$a": "1", "$b": "2", "$later": "3" })),
        (Some("stop"), 0, json!({ "$kept": "stored", "$a": "1" })),
    ] {
        let mut database = oracle.database(result);
        database["characters"][0]["triggerscript"] = json!([{ "comment": "", "type": "input", "conditions": [], "lowLevelAccess": true, "effect": [
            { "type": "impersonate", "role": "char", "value": "Kept." },
            { "type": "triggerlua", "code": "onInput = async(function(id) alertInput(id, 'Name?'):await() setChatVar(id, 'a', '1') addChat(id, 'char', 'Added.') \
                request(id, 'https://example.com/'):await() setChatVar(id, 'b', '2') end)" },
            { "type": "setvar", "operator": "=", "var": "later", "value": "3" },
        ] }]);
        let (_directory, store) = stored_database(database);
        let before = conversation(&lock(&store))["message"].as_array().unwrap().len();
        let (mut page, _, capture) = page(&store, case);
        *page.answers.lock().unwrap() = VecDeque::from(["Ada".to_owned()]);
        *page.during.lock().unwrap() = during.map(Value::from);
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        page.requests = Some(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::AcqRel);
            Box::pin(std::future::ready("{}".to_owned()))
        }));
        let reply = page.press(&Action::Input { text: "Hello".into() }, capture).await;
        assert_eq!((outcome(ended(&reply)), requests.load(Ordering::Acquire)), (json!("ran"), sent), "{during:?}");
        let saved = conversation(&lock(&store));
        assert_eq!(saved["scriptstate"], variables, "{during:?}");
        let added: Vec<&Value> = saved["message"].as_array().unwrap()[before..].iter().map(|row| &row["data"]).collect();
        assert_eq!(added, [&json!("Kept."), &json!("Added.")], "{during:?}");
        assert!(page.events.lock().unwrap().iter().all(|event| event["type"] != "error"), "{during:?}");
    }
}

/// Answers a case's model requests in order, a null reply as an Ollama error, which `requestChatData` throws.
async fn model_server(case: &Value) -> Option<loopback::Server> {
    use loopback::{respond, serve, End};
    let replies = case["replies"].as_array()?.clone();
    Some(serve(move |_, _| replies.iter().map(|reply| match reply.as_str() {
        Some(text) => respond("200 OK", &[("Content-Type", "application/json")],
            vec![json!({ "message": { "content": text }, "done": true }).to_string().into_bytes()], End::Finish),
        None => respond("500 Internal Server Error", &[("Content-Type", "application/json")], vec![br#"{"error":"Synthetic failure."}"#.to_vec()], End::Finish),
    }).collect()).await)
}
