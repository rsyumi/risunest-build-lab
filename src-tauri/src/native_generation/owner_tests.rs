use super::{
    inputs::{OllamaIntent, PreparationError},
    operation::{ActiveGeneration, DispatchState, Owner, OutputState, OwnerStatus, Phase, Start, Target, Ticket},
    owner::{self, OwnerExecution, OwnerHost, OwnerLimits, OwnerStore, ReadyOllama, RegistryLimits},
    service::{self, GenerationError, ReadyPreparation},
};
use crate::persistent_store::{
    commands::{hypa::native_cache::{CacheOpened, NativeCache}, PersistentStoreState},
    generation::{self, preparation_tests::with_sub_model, CancelReason, DispatchClaim, FailureDescriptor},
    lww, receive_batches, sync_selection::{BindingSelectionChange, SyncTarget}, ConversationMutation, PersistentStore, RootMutation, StoreError, StoreResult, WorkingSetCommit,
};
use loopback::{serve, Reply};
use risunest_ir::Budget;
use risunest_sync_wire::unit::UnitKey;
use serde_json::{json, value::RawValue, Value};
use std::{collections::VecDeque, process::Command, sync::{atomic::AtomicUsize, mpsc, Arc, Mutex}};
use tokio::sync::{oneshot, Notify};

const USER_AGENT: &str = "Mozilla/5.0 (Synthetic) RisuNest-owner-test";
const JOURNAL_KEY: &str = "native-generation-journal-v1";
// The request body the TS oracle observed for the admitted ordinary profile of ollama-text.json.
const ORACLE_REQUEST: &str = concat!(r#"{"model":"synthetic-model","messages":["#,
    r#"{"role":"system","content":"Synthetic main."},{"role":"system","content":"Synthetic description."},"#,
    r#"{"role":"system","content":"Synthetic persona."},{"role":"system","content":"[Start a new chat]"},"#,
    r#"{"role":"assistant","content":"Synthetic greeting."},{"role":"user","content":"First question."},"#,
    r#"{"role":"assistant","content":"First answer."},{"role":"user","content":"Second question."},"#,
    r#"{"role":"system","content":"Synthetic global note."},{"role":"system","content":"Synthetic author note."}],"stream":false}"#);

#[path = "memory_send_owner_tests.rs"]
pub(super) mod memory_send;
#[path = "gemini_send_commands_tests.rs"]
mod gemini_send;
#[path = "vertex_send_commands_tests.rs"]
mod vertex_send;
#[path = "openrouter_send_commands_tests.rs"]
mod openrouter_send;
#[path = "openai_send_oracle_support.rs"]
mod openai_send_oracle_support;
#[path = "nanogpt_send_commands_tests.rs"]
mod nanogpt_send;
#[path = "deepseek_send_commands_tests.rs"]
mod deepseek_send;
#[path = "mistral_send_commands_tests.rs"]
mod mistral_send;
#[path = "direct_reroll_commands_tests.rs"]
mod direct_reroll;
#[path = "sync_bound_send_oracle_tests.rs"]
mod sync_bound_send_oracle;
#[path = "plugin_editprocess_owner_tests.rs"]
mod plugin_editprocess;
#[path = "anthropic_keepalive_send_tests.rs"]
mod anthropic_keepalive_send;
#[path = "anthropic_batch_send_tests.rs"]
mod anthropic_batch;
#[path = "plugin_editoutput_owner_tests.rs"]
mod plugin_editoutput;
#[path = "tool_replay_send_tests.rs"]
mod tool_replay_send;
#[path = "body_intercepter_oracle_tests.rs"]
mod body_intercepter_oracle;
#[path = "tool_send_chat_tests.rs"]
mod tool_send_chat;
#[path = "tool_send_families_tests.rs"]
mod tool_send_families;
#[path = "cloud_send_owner_tests.rs"]
mod cloud_send;
#[path = "text_template_send_commands_tests.rs"]
mod text_template_send;
#[path = "text_plain_send_commands_tests.rs"]
mod text_plain_send;
#[path = "cohere_send_commands_tests.rs"]
mod cohere_send;
#[path = "reply_edits_tests.rs"]
mod reply_edits;
#[path = "view_hooks_tests.rs"]
mod view_hooks;
#[path = "tool_lists_tests.rs"]
mod tool_lists;
#[path = "trigger_modules_tests.rs"]
mod trigger_modules;
#[path = "lua_hosts_tests.rs"]
mod lua_hosts;
#[path = "model_records_tests.rs"]
mod model_records;
#[path = "reply_scripts_tests.rs"]
mod reply_scripts;
#[path = "lore_keys_tests.rs"]
mod lore_keys;
#[path = "aux_unselected_tests.rs"]
mod aux_unselected;
#[path = "memory_modes_tests.rs"]
mod memory_modes;
#[path = "send_previews_tests.rs"]
mod send_previews;
#[path = "aux_forms_tests.rs"]
mod aux_forms;
#[path = "history_modes_tests.rs"]
mod history_modes;
#[path = "waits_tests.rs"]
mod waits;
#[path = "paged_sends_tests.rs"]
mod paged_sends;
#[path = "send_errors_tests.rs"]
mod send_errors;
#[path = "stream_length_tests.rs"]
mod stream_length;
#[path = "image_reply_tests.rs"]
mod image_reply;
#[path = "aux_limits_tests.rs"]
mod aux_limits;
#[path = "local_ollama_tests.rs"]
mod local_ollama;

mod loopback {
    use std::{collections::VecDeque, sync::{Arc, Mutex}, time::Duration};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}, sync::Notify, task::{JoinHandle, JoinSet}};

    #[derive(Debug, Clone)]
    pub struct Request { pub method: String, pub path: String, pub headers: Vec<(String, String)>, pub body: Vec<u8>, pub received: tokio::time::Instant }
    impl Request {
        pub fn header(&self, name: &str) -> Option<&str> { self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str()) }
    }
    pub enum Reply {
        Respond { status: &'static str, body: Vec<u8> },
        Route(Arc<dyn Fn(&Request) -> Option<Reply> + Send + Sync>),
        RejectBody,
        HoldHeaders,
        HoldBody(Vec<u8>),
        Gated(Arc<Notify>, Box<Reply>),
        Stream(Vec<(Vec<u8>, Option<Arc<Notify>>)>),
        InterruptedStream(Vec<(Vec<u8>, Option<Arc<Notify>>)>),
        EventStream { content_type: Option<&'static str>, steps: Vec<(Vec<u8>, Option<Arc<Notify>>)>, interrupted: bool },
    }
    #[derive(Default)]
    struct Shared { requests: Mutex<Vec<Request>>, seen: Notify, stream_closed: Notify }
    pub struct Server { pub origin: String, shared: Arc<Shared>, task: JoinHandle<()> }
    impl Drop for Server { fn drop(&mut self) { self.task.abort(); } }
    impl Server {
        pub fn requests(&self) -> Vec<Request> { self.shared.requests.lock().unwrap().clone() }
        // A guard against a hung owner, not a timing assertion.
        pub async fn seen(&self) {
            tokio::time::timeout(Duration::from_secs(30), self.shared.seen.notified()).await.expect("loopback request was not received");
        }
        pub async fn stream_closed(&self) {
            tokio::time::timeout(Duration::from_secs(30), self.shared.stream_closed.notified()).await.expect("stream socket stayed open after Stop");
        }
    }
    // Each accepted connection takes the next reply; connections beyond the list are closed unanswered.
    pub async fn serve(replies: Vec<Reply>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let mut replies = VecDeque::from(replies);
        let shared = Arc::new(Shared::default());
        let handlers = shared.clone();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                while connections.try_join_next().is_some() {}
                connections.spawn(handle(stream, replies.pop_front(), handlers.clone()));
            }
        });
        Server { origin, shared, task }
    }
    async fn handle(mut stream: TcpStream, reply: Option<Reply>, shared: Arc<Shared>) {
        let Some(request) = read_request(&mut stream).await else { return };
        let reply = match reply {
            Some(Reply::Route(route)) => route(&request),
            Some(Reply::RejectBody) => Some(Reply::Respond {
                status: "403 Forbidden",
                body: serde_json::to_vec(&String::from_utf8_lossy(&request.body)).unwrap(),
            }),
            other => other,
        };
        shared.requests.lock().unwrap().push(request);
        shared.seen.notify_one();
        let Some(mut reply) = reply else { return };
        while let Reply::Gated(release, next) = reply { release.notified().await; reply = *next; }
        let content_type = match &reply {
            Reply::EventStream { content_type, .. } => *content_type,
            _ => Some("application/x-ndjson"),
        };
        let interrupted = matches!(reply, Reply::InterruptedStream(_) | Reply::EventStream { interrupted: true, .. });
        match reply {
            Reply::Respond { status, body } => {
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                if stream.write_all(head.as_bytes()).await.is_ok() && stream.write_all(&body).await.is_ok() { let _ = stream.shutdown().await; }
            }
            Reply::HoldHeaders => closed(&mut stream).await,
            Reply::HoldBody(part) => {
                let mut head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                head.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes()); head.extend_from_slice(&part); head.extend_from_slice(b"\r\n");
                if stream.write_all(&head).await.is_ok() && stream.flush().await.is_ok() { closed(&mut stream).await; }
            }
            Reply::Stream(steps) | Reply::InterruptedStream(steps) | Reply::EventStream { steps, .. } => {
                let mut head = "HTTP/1.1 200 OK\r\n".to_owned();
                if let Some(content_type) = content_type { head.push_str(&format!("Content-Type: {content_type}\r\n")); }
                head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
                if stream.write_all(head.as_bytes()).await.is_err() { return; }
                for (bytes, release) in steps {
                    if let Some(release) = release {
                        let mut discarded = [0; 1];
                        tokio::select! {
                            _ = release.notified() => (),
                            _ = stream.read(&mut discarded) => { shared.stream_closed.notify_one(); return; },
                        }
                    }
                    let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
                    chunk.extend(bytes);
                    chunk.extend_from_slice(b"\r\n");
                    if stream.write_all(&chunk).await.is_err() || stream.flush().await.is_err() { return; }
                }
                if !interrupted && stream.write_all(b"0\r\n\r\n").await.is_ok() { let _ = stream.shutdown().await; }
            }
            Reply::Gated(..) | Reply::Route(_) | Reply::RejectBody => unreachable!(),
        }
    }
    // The client sends nothing after its request, so this read returns only once it closes.
    async fn closed(stream: &mut TcpStream) { let _ = stream.read(&mut [0; 1]).await; }
    async fn read_request(stream: &mut TcpStream) -> Option<Request> {
        let mut data = Vec::new(); let mut block = [0; 4096];
        let head = loop {
            if let Some(index) = data.windows(4).position(|window| window == b"\r\n\r\n") { break index + 4; }
            let read = stream.read(&mut block).await.ok()?;
            if read == 0 { return None; }
            data.extend_from_slice(&block[..read]);
        };
        let text = std::str::from_utf8(&data[..head]).ok()?;
        let mut lines = text.split("\r\n");
        let mut request_line = lines.next()?.split(' ');
        let method = request_line.next()?.to_owned();
        let path = request_line.next()?.to_owned();
        let headers = lines.filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned())).collect::<Vec<_>>();
        let length = headers.iter().find(|(name, _)| name == "content-length").map_or(Some(0), |(_, value)| value.parse::<usize>().ok())?;
        let mut body = data[head..].to_vec();
        while body.len() < length {
            let read = stream.read(&mut block).await.ok()?;
            if read == 0 { return None; }
            body.extend_from_slice(&block[..read]);
        }
        Some(Request { method, path, headers, body, received: tokio::time::Instant::now() })
    }
}

fn reply(content: &str, thinking: Option<&str>) -> Reply {
    let thinking = thinking.map(|value| format!(r#","thinking":{value}"#)).unwrap_or_default();
    Reply::Respond { status: "200 OK", body: format!(
        r#"{{"model":"synthetic-model","created_at":"2026-10-25T00:00:00Z","message":{{"role":"assistant","content":{content}{thinking}}},"done":true}}"#).into_bytes() }
}

fn gated(release: &Arc<Notify>, reply: Reply) -> Reply { Reply::Gated(release.clone(), Box::new(reply)) }

#[derive(serde::Deserialize)]
struct ResponseCase {
    id: String,
    #[serde(rename = "oracleScope")]
    oracle_scope: String,
    content: Box<RawValue>,
    #[serde(default)]
    thinking: Option<Box<RawValue>>,
    route: String,
    output: Option<Box<RawValue>>,
    #[serde(rename = "nativeOutput")]
    native_output: Option<String>,
    #[serde(rename = "continue", default)]
    continuation: bool,
    #[serde(rename = "historyWindow", default)]
    history_window: bool,
    #[serde(rename = "midflightDefaults", default)]
    midflight_defaults: Option<Value>,
}

// Raw values keep isolated surrogate escapes exactly as the fixture writes them.
fn raw_response_cases() -> Vec<Box<RawValue>> {
    #[derive(serde::Deserialize)]
    struct Fixture { cases: Vec<Box<RawValue>> }
    serde_json::from_str::<Fixture>(include_str!("../../../tests/fixtures/native-generation/ollama-owner-response.json")).unwrap().cases
}

fn raw_output_trigger_cases() -> Vec<Box<RawValue>> {
    #[derive(serde::Deserialize)]
    struct Fixture { cases: Vec<Box<RawValue>> }
    serde_json::from_str::<Fixture>(include_str!("../../../tests/fixtures/native-generation/ollama-owner-output-triggers.json")).unwrap().cases
}

fn response_cases() -> Vec<ResponseCase> {
    raw_response_cases().into_iter().map(|case| serde_json::from_str::<ResponseCase>(case.get()).unwrap())
        .filter(|case| !case.continuation).collect()
}

fn text_fixture() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-text.json")).unwrap()
}

enum Fault {
    Unavailable,
    // The real segment completes, but its caller cannot observe the acknowledgement.
    LoseAcknowledgement,
    After(Box<dyn FnOnce(&mut PersistentStore) + Send>),
    Before(Box<dyn FnOnce(&mut PersistentStore) + Send>),
    Retained { after: bool, fail: bool, entered: oneshot::Sender<()>, release: mpsc::Receiver<()> },
    // Waits before the segment starts, after telling the test it was reached.
    Hold { entered: oneshot::Sender<()>, release: mpsc::Receiver<()> },
    // Tells the test once the output commit is admitted under the segment gate.
    Admitted(oneshot::Sender<()>),
    // Commits, then loses the journal's resolution and the reply, as a crash after the library commit would.
    LoseReply,
    // LoseReply at the commit after this many others, whichever segment holds it. The process ends there.
    EndAtCommit(usize),
    // Interrupts after the intent is durable, then leaves it quarantined for exact recovery.
    InterruptedOffer,
    // Runs between the output snapshot and its commit, as another writer would.
    Race(Box<dyn FnOnce() + Send>),
}

struct TestAccess {
    store: Mutex<PersistentStore>,
    faults: Mutex<VecDeque<Option<Fault>>>,
    // The next segment that stores this value of the variable `waiting` ends once the sender is gone.
    wait: Mutex<Option<(&'static str, mpsc::Receiver<()>)>>,
    cache_opens: Arc<AtomicUsize>,
}

fn journal(store: &PersistentStore) -> String {
    store.device_store().unwrap().connection().query_row("SELECT value FROM device_settings WHERE key=?1", [JOURNAL_KEY], |row| row.get(0)).unwrap()
}

fn journal_effect_receipts(store: &PersistentStore, ticket: &Ticket) -> Vec<(String, String, i64)> {
    let body: Value = serde_json::from_str(&journal(store)).unwrap();
    let effects = &body["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["effects"];
    let mut receipts = effects.as_object().unwrap().values().filter_map(|state| state["Settled"]["receipt"].as_array())
        .map(|receipt| serde_json::from_value::<(String, String, i64)>(Value::Array(receipt.clone())).unwrap()).collect::<Vec<_>>();
    receipts.sort(); receipts
}

fn stored_effect_receipts(harness: &Harness) -> Vec<(String, String, i64)> {
    let library = rusqlite::Connection::open_with_flags(
        harness.directory.path().join("persistent").join(crate::persistent_store::DATABASE_FILE),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut statement = library.prepare("SELECT request_id,digest,revision FROM lww_requests ORDER BY request_id").unwrap();
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

fn pending_effect_intents(store: &PersistentStore) -> Vec<(String, String, String, String, i64)> {
    let mut statement = store.device_store().unwrap().connection().prepare(
        "SELECT request_id,authority,body,digest,complete FROM lww_intents ORDER BY request_id").unwrap();
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))).unwrap();
    rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

std::thread_local! {
    static READY_HANDOFF: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn ready_handoff_observed() {
    if let Some(hook) = READY_HANDOFF.with(|slot| slot.borrow_mut().take()) { hook(); }
}

struct PreparingHooks;
impl Drop for PreparingHooks {
    fn drop(&mut self) {
        READY_HANDOFF.with(|hook| hook.borrow_mut().take());
        lww::BEFORE_COMMIT_ADMISSION.with(|hook| hook.borrow_mut().take());
        lww::BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take());
        lww::AFTER_INTENT_RESERVED.with(|hook| hook.borrow_mut().take());
        generation::BEFORE_CHECKPOINT_COMMIT.with(|hook| hook.borrow_mut().take());
        generation::BEFORE_PREPARING_JOURNAL_ADMISSION.with(|hook| hook.borrow_mut().take());
    }
}

// Whether a script or trigger of the send stored that it waits.
fn waits_as(store: &PersistentStore, waiting: &str) -> bool {
    store.read_conversation("character", "conversation", None).unwrap().unwrap().value["scriptstate"]["$waiting"] == waiting
}

impl OwnerStore for TestAccess {
    fn segment(&self, work: &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()> {
        let _hooks = PreparingHooks;
        let fault = self.faults.lock().unwrap().pop_front().flatten();
        if let Some(Fault::Unavailable) = fault { return Err(StoreError::Validation { message: "synthetic-store-unavailable".into() }); }
        let fault = match fault {
            Some(Fault::Hold { entered, release }) => { let _ = entered.send(()); release.recv().unwrap(); None }
            fault => fault,
        };
        let (fault, mut retained) = match fault {
            Some(Fault::Retained { after, fail, entered, release }) => (None, Some((after, fail, entered, release))),
            fault => (fault, None),
        };
        if retained.as_ref().is_some_and(|value| !value.0) {
            let (_, fail, entered, release) = retained.take().unwrap();
            entered.send(()).ok(); release.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
            if fail { return Err(StoreError::Validation { message: "synthetic-before-access-error".into() }); }
        }
        let lose_acknowledgement = matches!(&fault, Some(Fault::LoseAcknowledgement));
        let (fault, after) = match fault { Some(Fault::After(after)) => (None, Some(after)), fault => (fault, None) };
        let (fault, before) = match fault { Some(Fault::Before(before)) => (None, Some(before)), fault => (fault, None) };
        let mut store = self.store.lock().unwrap();
        if let Some(before) = before { before(&mut store); }
        if matches!(fault, Some(Fault::InterruptedOffer)) {
            lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic interrupted offer"))));
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&mut store))).is_err());
            let journal: Value = serde_json::from_str(&journal(&store)).unwrap();
            let request_id = journal["journal"]["records"].as_object().unwrap().values()
                .find_map(|record| record["attempt"]["request_id"].as_str()).unwrap();
            store.device_store().unwrap().connection().execute(
                "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,3,'synthetic',1)", [request_id]).unwrap();
            return Err(StoreError::Validation { message: "synthetic-interrupted-offer".into() });
        }
        let ends_after = if let Some(Fault::EndAtCommit(others)) = &fault { Some(*others) } else { None };
        let lost = match fault {
            Some(Fault::Race(racer)) => {
                generation::BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(racer as Box<dyn FnOnce()>));
                None
            }
            Some(Fault::Admitted(admitted)) => {
                lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || { let _ = admitted.send(()); })));
                None
            }
            Some(Fault::LoseReply | Fault::EndAtCommit(_)) => {
                let observer = store.open_native_job_store().unwrap();
                let captured = Arc::new(Mutex::new(None));
                let slot = captured.clone();
                lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || { *slot.lock().unwrap() = Some(journal(&observer)); })));
                Some(captured)
            }
            _ => None,
        };
        work(&mut store);
        if let Some((_, fail, entered, release)) = retained {
            entered.send(()).ok(); release.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
            if fail { return Err(StoreError::Validation { message: "synthetic-after-access-error".into() }); }
        }
        if let Some(after) = after { after(&mut store); }
        let held = self.wait.lock().unwrap().take_if(|(waiting, _)| waits_as(&store, waiting));
        if let Some((_, release)) = held { let _ = release.recv(); }
        if lose_acknowledgement { return Err(StoreError::Validation { message: "synthetic-lost-acknowledgement".into() }); }
        lww::BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take());
        generation::BEFORE_CHECKPOINT_COMMIT.with(|hook| hook.borrow_mut().take());
        if let Some(captured) = lost {
            let issued = captured.lock().unwrap().take();
            if let Some(others) = ends_after {
                let mut faults = self.faults.lock().unwrap();
                if others > 0 || issued.is_none() {
                    faults.push_front(Some(Fault::EndAtCommit(others - usize::from(issued.is_some()))));
                    return Ok(());
                }
                faults.extend((0..32).map(|_| Some(Fault::Unavailable)));
            }
            let issued = issued.expect("the lost segment committed output");
            store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?1 WHERE key=?2", [issued.as_str(), JOURNAL_KEY]).unwrap();
            return Err(StoreError::Validation { message: "synthetic-lost-reply".into() });
        }
        Ok(())
    }

    fn memory_cache(&self) -> StoreResult<NativeCache> {
        let store = self.store.lock().unwrap().open_native_job_store()?;
        let cache_opens = self.cache_opens.clone();
        let opened = CacheOpened(Arc::new(move |_| {
            cache_opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        Ok(NativeCache::new(Arc::new(PersistentStoreState::with_test_store(store)), Arc::new(|| {})).observe_opens(opened))
    }
}

struct Harness { directory: tempfile::TempDir, store: PersistentStore, intent: OllamaIntent, access: Arc<TestAccess>, host: OwnerHost, message_count: usize }

fn setup(origin: &str, root: Value, messages: Option<Value>) -> Harness { setup_with(origin, root, messages, &[]) }

// Further conversations of the same character, each a separate generation target.
fn setup_many(origin: &str, conversations: &[&str]) -> Harness { setup_with(origin, json!({}), None, conversations) }

fn setup_with(origin: &str, root: Value, messages: Option<Value>, conversations: &[&str]) -> Harness {
    let fixture = text_fixture();
    let mut database = fixture["root"].clone();
    database["ollamaURL"] = json!(origin);
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = messages.unwrap_or_else(|| fixture["messages"].clone());
    let mut character = fixture["character"].clone();
    let mut chats = vec![conversation.clone()];
    chats.extend(conversations.iter().map(|id| { let mut chat = conversation.clone(); chat["id"] = json!(id); chat }));
    character["chats"] = json!(chats);
    database["characters"] = json!([character]);
    database["botPresets"] = json!([with_sub_model(&root, fixture["preset"].clone())]);
    setup_database(database)
}

// The first character's first conversation with preset-a is the generation target.
fn setup_database(mut database: Value) -> Harness {
    let characters = database.as_object_mut().unwrap().remove("characters").unwrap();
    let message_count = characters[0]["chats"][0]["message"].as_array().unwrap().len();
    let presets = database.as_object_mut().unwrap().remove("botPresets").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &database).unwrap();
    store.replace_put_presets(&stage.staging_id, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage.staging_id, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage.staging_id, Some(0)).unwrap();
    let intent = OllamaIntent { effective_preset_id: "preset-a".into(), mode: Default::default(), host: None, history_window: None, target: Target {
        character_id: "character".into(), conversation_id: "conversation".into(), expected_revision: store.revision().unwrap(),
        library_identity: store.library_identity().unwrap(), binding_authority: store.lww_binding_authority().unwrap() } };
    let access = Arc::new(TestAccess {
        store: Mutex::new(store.open_native_job_store().unwrap()), faults: Mutex::new(VecDeque::new()), wait: Mutex::default(), cache_opens: Arc::default(),
    });
    Harness { directory, store, intent, access, host: OwnerHost::new(USER_AGENT).unwrap(), message_count }
}

impl Harness {
    /// Every send holds only the last message and reads the others from the store.
    fn page_history(&mut self) { self.read_history(generation::HistoryPaging { complete: 0, tail: 1 }); }
    /// Every send holds all messages with every stored field, so nothing is left to read from the store.
    fn hold_history(&mut self) { self.read_history(generation::HistoryPaging { complete: usize::MAX, tail: 1 }); }
    fn read_history(&mut self, paging: generation::HistoryPaging) {
        self.store.history_paging = paging;
        self.access.store.lock().unwrap().history_paging = paging;
    }
    fn reserve(&mut self) -> Ticket { self.reserve_in("conversation") }
    fn reserve_in(&mut self, conversation_id: &str) -> Ticket {
        self.intent.target.conversation_id = conversation_id.into();
        self.intent.target.expected_revision = self.store.revision().unwrap();
        self.intent.target.binding_authority = self.store.lww_binding_authority().unwrap();
        service::reserve_ollama(&mut self.store, &self.intent).unwrap()
    }
    async fn ready(&mut self) -> ReadyOllama { self.ready_in("conversation", RegistryLimits::PRODUCTION).await }
    async fn ready_in(&mut self, conversation_id: &str, limits: RegistryLimits) -> ReadyOllama {
        let ticket = self.reserve_in(conversation_id);
        self.ready_for(&ticket, limits).await
    }
    async fn ready_for(&self, ticket: &Ticket, limits: RegistryLimits) -> ReadyOllama {
        match self.prepare_limited(ticket, limits).await.unwrap() {
            ReadyPreparation::Ready(ready) => { assert!(ready.status().phase == Phase::Running && ready.status().preparation_ready); ready }
            other => panic!("not ready: {other:?}"),
        }
    }
    // The command's owned preparation, through the same access as the owner.
    async fn prepare(&self, ticket: &Ticket) -> service::PreparationServiceResult<ReadyPreparation> { self.prepare_limited(ticket, RegistryLimits::PRODUCTION).await }
    async fn prepare_limited(&self, ticket: &Ticket, limits: RegistryLimits) -> service::PreparationServiceResult<ReadyPreparation> {
        service::prepare_ready_ollama_async_limited(ticket.clone(), self.host.clone(), self.access.clone(), Arc::default(), limits, None, None).await
    }
    // The unowned compatibility entry, for the Ready records whose send effects the owner still writes.
    fn ready_unowned(&mut self) -> ReadyOllama {
        let ticket = self.reserve();
        match service::prepare_ready_ollama(&mut self.store, &ticket, &self.host).unwrap() {
            ReadyPreparation::Ready(ready) => { assert!(ready.status().phase == Phase::Running && ready.status().preparation_ready); ready }
            other => panic!("not ready: {other:?}"),
        }
    }
    fn preparing(&self, ticket: &Ticket) -> tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>> {
        tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), self.host.clone(), self.access.clone(), Arc::default(), None, None))
    }
    fn cache_opens(&self) -> usize { self.access.cache_opens.load(std::sync::atomic::Ordering::SeqCst) }
    fn faults(&self, faults: Vec<Option<Fault>>) { *self.access.faults.lock().unwrap() = faults.into(); }
    /// A script that stored `waiting` begins its wait only once the returned sender is dropped. A test that acts before that is
    /// never too late, however short the wait is.
    fn hold_wait(&self, waiting: &'static str) -> mpsc::Sender<()> {
        let (release, held) = mpsc::channel();
        *self.access.wait.lock().unwrap() = Some((waiting, held));
        release
    }
    // Output tapes name dispatch then output; Variables and the fenced context read precede those segments.
    fn output_faults(&self, mut faults: Vec<Option<Fault>>) { faults.insert(1, None); faults.insert(0, None); self.faults(faults); }
    fn execute_with(&self, ready: ReadyOllama, limits: OwnerLimits) -> tokio::task::JoinHandle<OwnerExecution> {
        tokio::spawn(owner::execute_ready_ollama(ready, self.access.clone(), limits))
    }
    fn execute(&self, ready: ReadyOllama) -> tokio::task::JoinHandle<OwnerExecution> { self.execute_with(ready, OwnerLimits::production()) }
    fn conversation(&self) -> Value { self.store.read_conversation("character", "conversation", None).unwrap().unwrap().value }
    fn messages(&self) -> Vec<Value> { self.conversation()["message"].as_array().unwrap().clone() }
    fn evidence(&self, ticket: &Ticket) -> OwnerStatus { service::owner_status(&self.store, ticket).unwrap() }
    fn commit(&mut self, commit: WorkingSetCommit) { self.store.commit(&WorkingSetCommit { expected_revision: self.store.revision().unwrap(), ..commit }).unwrap(); }
}

// A guard against a hung owner, not a timing assertion.
async fn prepared(task: tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>>) -> service::PreparationServiceResult<ReadyPreparation> {
    tokio::time::timeout(std::time::Duration::from_secs(60), task).await.expect("preparation did not finish").unwrap()
}

fn preparation_observer(harness: &Harness, ticket: &Ticket) -> (std::sync::Weak<()>, super::ollama_decode::Cancellation) {
    owner::preparation_control(&owner::scope(&harness.store).unwrap(), ticket).unwrap()
}

fn hold_preparation(harness: &Harness, segment: usize) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (entered, ready) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    let mut faults = (0..segment).map(|_| None).collect::<Vec<_>>();
    faults.push(Some(Fault::Hold { entered, release: wait }));
    harness.faults(faults);
    (ready, release)
}

async fn finish(task: tokio::task::JoinHandle<OwnerExecution>) -> OwnerExecution {
    tokio::time::timeout(std::time::Duration::from_secs(60), task).await.expect("owner execution did not finish").unwrap()
}

fn phase(execution: &OwnerExecution) -> Phase { execution.result.as_ref().unwrap().phase.clone() }

fn failure(category: &str, detail: Option<&str>, stage: Option<&str>) -> Option<FailureDescriptor> {
    Some(FailureDescriptor { category: category.into(), detail: detail.map(Into::into), stage: stage.map(Into::into), http_status: None })
}

fn now_millis() -> u64 {
    u64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

// TS counts the send and stamps the interaction time once, then records the memory marker before the request.
fn assert_send_effects(harness: &Harness, since: u64) {
    assert_eq!(harness.store.read_root(None).unwrap().value["statics"], json!({"messages": 1, "imports": 0}));
    let interaction = harness.store.read_character("character", None).unwrap().unwrap().value["lastInteraction"].as_u64().unwrap();
    assert!(interaction >= since && interaction <= now_millis());
    assert_eq!(harness.conversation()["lastMemory"], "NewChat");
}

fn assert_output_row(harness: &Harness, ticket: &Ticket, execution: &OwnerExecution, data: &str) {
    assert_output_row_at(harness, ticket, execution, data, 1);
}

fn assert_output_row_at(harness: &Harness, ticket: &Ticket, execution: &OwnerExecution, data: &str, sequence: u64) {
    assert_labeled_output_row_at(harness, ticket, execution, data, "Ollama Local synthetic-model", sequence);
}

fn assert_labeled_output_row(harness: &Harness, ticket: &Ticket, execution: &OwnerExecution, data: &str, model: &str) {
    assert_labeled_output_row_at(harness, ticket, execution, data, model, 1);
}

fn assert_labeled_output_row_at(harness: &Harness, ticket: &Ticket, execution: &OwnerExecution, data: &str, model: &str, sequence: u64) {
    let messages = harness.messages();
    assert_eq!(messages.len(), harness.message_count + 1);
    let row = messages.last().unwrap();
    let status = harness.store.generation_status(ticket).unwrap();
    assert_eq!((row["role"].as_str(), row["data"].as_str(), row["saying"].as_str()), (Some("char"), Some(data), Some("character")));
    assert_eq!(row["chatId"].as_str(), Some(status.message_id.as_str()));
    let info = &row["generationInfo"];
    assert_eq!((info["model"].as_str(), info["generationId"].as_str()), (Some(model), Some(status.message_id.as_str())));
    assert!(["inputTokens", "outputTokens", "maxContext"].iter().all(|key| info[key].is_u64()));
    let timing = info["stageTiming"].as_object().unwrap();
    assert_eq!(timing.keys().map(String::as_str).collect::<Vec<_>>(), ["stage1", "stage2", "stage3", "stage4"]);
    assert!(timing.values().all(Value::is_u64));
    assert_eq!(row["promptInfo"], json!({}));
    let receipt = execution.output.clone().expect("exact output receipt");
    assert_eq!((receipt.source_sequence, receipt.output_hash.as_str()), (sequence, risunest_sync_wire::hash(data.as_bytes()).as_str()));
    assert_eq!(status.committed_revision, Some(receipt.receipt_revision));
    assert_eq!(harness.evidence(ticket).output, OutputState::Committed(receipt));
}

#[tokio::test]
async fn cloud_owner_uses_the_effective_preset_and_adopts_replies_without_journaling_credentials() {
    const KEY: &str = "synthetic-native-ollama-cloud-owner-key";
    const MODEL: &str = "synthetic-cloud:latest";
    for streaming in [false, true] {
        let replies = if streaming {
            vec![Reply::Stream(vec![
                (br#"{"message":{"thinking":"first ","content":"Cloud "}}"#.to_vec(), None),
                (br#"{"message":{"thinking":"second","content":"answer"},"done":true}"#.to_vec(), None),
            ])]
        } else {
            vec![Reply::Respond { status: "200 OK",
                body: br#"{"message":{"thinking":"first second","content":"Cloud answer"}}"#.to_vec() }]
        };
        let server = serve(replies).await;
        let fixture = text_fixture();
        let mut database = fixture["root"].clone();
        let mut preset = fixture["preset"].clone();
        let mut character = fixture["character"].clone();
        let mut conversation = fixture["conversation"].clone();
        conversation["message"] = fixture["messages"].clone();
        character["chats"] = json!([conversation]);
        preset["aiModel"] = json!("ollama-cloud");
        database["aiModel"] = json!("ollama-hosted");
        database["ollamaURL"] = json!(server.origin);
        database["ollamaCloudModel"] = json!(MODEL);
        database["ollamaCloudModelName"] = json!(if streaming { "" } else { "Synthetic Cloud" });
        database["ollamaApiKey"] = json!(KEY);
        database["ollamaRequestFormat"] = json!(15);
        database["ollamaThinkingMode"] = json!("high");
        database["useStreaming"] = json!(streaming);
        database["botPresets"] = json!([preset]);
        database["characters"] = json!([character]);
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        assert!(server.requests().is_empty());
        assert!(!journal(&harness.store).contains(KEY));
        ready.set_cloud_test_origin(&server.origin);
        let output = finish(harness.execute(ready)).await;
        assert_eq!(phase(&output), Phase::Completed);
        let label = if streaming { "Ollama Cloud synthetic-cloud:latest" } else { "Ollama Cloud Synthetic Cloud" };
        assert_labeled_output_row(
            &harness, &ticket, &output, "<Thoughts>\nfirst second\n</Thoughts>\n\nCloud answer", label,
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!((&*requests[0].method, &*requests[0].path), ("POST", "/api/chat"));
        assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {KEY}").as_str()));
        let wire: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let mut expected: Value = serde_json::from_str(ORACLE_REQUEST).unwrap();
        expected["model"] = json!(MODEL);
        expected["think"] = json!("high");
        expected["stream"] = json!(streaming);
        assert_eq!(wire, expected);
        assert!(!journal(&harness.store).contains(KEY));
        assert!(!serde_json::to_string(&harness.messages()).unwrap().contains(KEY));
        assert!(!format!("{output:?}").contains(KEY));
    }
}

#[tokio::test]
async fn main_send_uses_the_protected_model_and_its_own_parameters_and_credential() {
    use crate::persistent_store::generation::preparation_tests::database;
    let server = serve(vec![Reply::Respond { status: "200 OK",
        body: br#"{"choices":[{"message":{"role":"assistant","content":"Custom reply."}}]}"#.to_vec() }]).await;
    let mut harness = setup_database(database(&json!({
        "root": {
            "ollamaURL": server.origin, "openAIKey": "synthetic-default-key",
            "customModels": [{"id":"xcustom:::chosen", "name":"Chosen", "internalId":"synthetic-target", "format":0,
                "url":format!("{}/v1/chat/completions",server.origin), "flags":[6,8,14], "key":"", "params":""}],
            "doNotChangeSeperateModels":true, "seperateParametersByModel":true,
            "disableSeperateParameterChangeOnPresetChange":true,
            "protectedPresetValues": {
                "seperateModelsForAxModels":true, "seperateModels":{"model":"xcustom:::chosen"},
                "seperateParameters":{"overrides":{"xcustom:::chosen":{"temperature":61},"ollama-hosted":{"temperature":83}}}
            }
        },
        "preset": {
            "aiModel":"ollama-hosted", "seperateModelsForAxModels":true, "seperateModels":{"model":"unwired-model"},
            "seperateParametersEnabled":true, "seperateParameters":{"overrides":{"xcustom:::chosen":{"temperature":39}}}
        }
    })));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{execution:?}");
    assert_eq!(requests[0].path, "/v1/chat/completions");
    assert_eq!(requests[0].header("authorization"), Some("Bearer"));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["model"], "synthetic-target");
    assert_eq!(body["temperature"], 0.61);
    assert_output_row(&harness, &ticket, &execution, "Custom reply.");
}

#[tokio::test]
async fn v3_base_image_reaches_the_overridden_openai_request() {
    use super::{cbs::PluginCapture, openai_transport::tests::completion};
    let server = serve(vec![Reply::Respond { status: "200 OK", body: completion() }]).await;
    let base = "pluginmodel:::fixture";
    let mut harness = output_harness(&server.origin, &json!({
        "preset":{"aiModel":base,"seperateModelsForAxModels":true,"seperateModels":{"model":"reverse_proxy"},
            "customAPIFormat":0,"customProxyRequestModel":"synthetic-target","enableCustomFlags":true,"customFlags":[6],
            "forceReplaceUrl":format!("{}/v1/chat/completions",server.origin)},
        "messages":[{"role":"user","chatId":"ask","data":"Look {{inlay::photo}}"}]
    }));
    harness.intent.host.as_mut().unwrap().plugins = Some(PluginCapture {
        settled: true, provider: Some(serde_json::from_value(json!({
            "name":"fixture","registered":true,"model":{"id":base,"name":"Fixture","shortName":"F","fullName":"Fixture",
                "internalID":base,"provider":4,"format":12,"flags":[0,6],"parameters":[],"tokenizer":0}
        })).unwrap()), ..Default::default()
    });
    harness.host.inlays = Some(Arc::new(|_, _, settings, _, _| {
        assert!(settings.image_input);
        Ok(crate::native_media::SendMedia::Stored { kind: "image".into(), mime: "image/png".into(),
            bytes: vec![1, 2, 3], width: Some(1), height: Some(1) })
    }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{execution:?}");
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["model"], "synthetic-target");
    assert!(body["messages"].as_array().unwrap().iter().any(|message|
        message["content"][0]["image_url"]["url"] == "data:image/png;base64,AQID"));
    assert_labeled_output_row(&harness, &ticket, &execution, "Synthetic reply.", base);
}

#[tokio::test]
async fn a_send_holds_as_many_files_as_the_user_is_told() {
    use super::{aux_request::tests::{parted_limits, PROMISED_FILES}, openai_transport::tests::completion};
    for (count, triggers) in [(2, json!([])), (3, json!([])), (2, first_message_trigger()), (3, first_message_trigger())] {
        let edits = triggers.as_array().unwrap().len();
        // An attempt that fails is repeated with the messages that the trigger left.
        let server = serve(vec![Reply::Respond { status: "500 Synthetic", body: b"{}".to_vec() },
            Reply::Respond { status: "200 OK", body: completion() }]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"requestRetrys":1}, "character":{"triggerscript":triggers},
            "preset":{"aiModel":"reverse_proxy","customAPIFormat":0,"customProxyRequestModel":"synthetic-target","enableCustomFlags":true,
                "customFlags":[0,6],"forceReplaceUrl":format!("{}/v1/chat/completions",server.origin)},
            "messages":[{"role":"user","chatId":"ask","data":format!("Look{}", " {{inlay::photo}}".repeat(count))}]
        }));
        harness.host.inlays = Some(Arc::new(|_, _, _, _, _| Ok(crate::native_media::SendMedia::Stored { kind: "image".into(),
            mime: "image/png".into(), bytes: vec![0; PROMISED_FILES / 2 / 3 * 3], width: Some(1), height: Some(1) })));
        let ready = harness.ready().await;
        let execution = finish(harness.execute_with(ready, parted_limits())).await;
        let requests = server.requests();
        if count == 3 {
            // Each file is below the limit, only all of them together are not. The page knows this limit by its name.
            assert_eq!(execution.diagnostic.unwrap().failure, failure("limit", Some("text-units"), None).unwrap());
            assert!(requests.is_empty());
            continue;
        }
        assert_eq!(requests.len(), 2, "{execution:?}");
        for request in requests {
            let files = request.body.split(|byte| *byte != b'A').filter(|run| run.len() == PROMISED_FILES / 2 / 3 * 4).count();
            assert_eq!(files, 2, "{} bytes", request.body.len());
            assert_eq!(request.body.windows(6).filter(|part| **part == *b"Edited").count(), edits);
        }
    }
}

pub(super) fn first_message_trigger() -> Value {
    json!([{"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Edited","valueType":"value","indent":0}]}])
}

#[test]
fn a_request_trigger_takes_more_files_than_one_text_may_hold() {
    use super::{cbs::Draws, request_triggers::{RequestView, Rules}, rng::RunEntropy};
    use risunest_ir::{Limits, OwnedVec, Text, Value as Ir};
    let mut harness = output_harness("http://127.0.0.1:9", &json!({"character":{"triggerscript":first_message_trigger()}}));
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    let limits = Limits { max_json_bytes: 1 << 18, max_text_units: 1 << 18, ..super::prepare::PREPARATION_LIMITS };
    let request = Budget::new(super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
    let text = |value: &str| Ir::Text(Text::from_str(value, &request).unwrap());
    let file = "A".repeat(200 << 10);
    let mut rows = OwnedVec::new(&request).unwrap();
    for (role, content) in [("system", "Guide"), ("user", file.as_str()), ("user", file.as_str())] {
        let mut row = OwnedVec::new(&request).unwrap();
        for (key, value) in [("role", role), ("content", content)] { row.push((Text::from_str(key, &request).unwrap(), text(value))).unwrap(); }
        rows.push(Ir::Object(row)).unwrap();
    }
    let mut messages = Ir::Array(rows);
    let contents = |messages: &Ir| messages.array().unwrap().iter().map(|row| match row.object().unwrap().iter().find(|(key, _)| key.equals_ascii(b"content")) {
        Some((_, Ir::Text(content))) => (content.as_unicode().unwrap().to_owned(), content.as_unicode().unwrap().as_ptr()),
        other => panic!("{other:?}"),
    }).collect::<Vec<_>>();
    let before = contents(&messages);
    let run = Budget::new(limits, Arc::default()).unwrap();
    let rules = Rules::capture(&snapshot, RequestView::default(), &run).unwrap().unwrap();
    rules.apply(&mut messages, RunEntropy::new(&Draws::Fresh), &run).unwrap();
    let sent = contents(&messages);
    assert_eq!(sent[0].0, "Edited");
    // The files are not copied.
    assert!(sent[1..] == before[1..], "{:?} from {:?}", sent.iter().map(|(text, at)| (text.len(), at)).collect::<Vec<_>>(),
        before.iter().map(|(text, at)| (text.len(), at)).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_request_trigger_takes_every_text_that_its_request_may_hold() {
    use super::{request_triggers::{apply_owned, RequestView, Rules}, ollama_decode::Cancellation};
    use risunest_ir::{Text, Value as Ir};
    let mut harness = output_harness("http://127.0.0.1:9", &json!({"character":{"triggerscript":first_message_trigger()}}));
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    let data = "A".repeat((60 << 20) / 3 * 4);
    // The page sends its files as texts within the limits of the request. The store reads them within smaller ones.
    for (source, limits) in [("page", OwnerLimits::production().compat), ("store", super::prepare::PREPARATION_LIMITS)] {
        let budget = Budget::new(limits, Arc::default()).unwrap();
        let file = if source == "page" { Text::from_str(&data, &budget) } else { Text::from_file(data.clone(), &budget) }.unwrap();
        let mut raw = super::prepare::ir_value(&json!([{"role":"system","content":"Guide"},{"role":"user","content":"Look"}]), 0, &budget).unwrap();
        let Ir::Array(rows) = &mut raw else { unreachable!() };
        rows.as_mut_slice()[1].define(Text::from_str("file", &budget).unwrap(), Ir::Text(file), &budget).unwrap();
        let rules = Rules::capture(&snapshot, RequestView::default(), &budget).unwrap().unwrap();
        let (_, edited) = apply_owned(rules, raw, &budget, &Cancellation::new()).await.unwrap_or_else(|error| panic!("{source}: {error:?}"));
        let rows = edited.array().unwrap();
        let text = |row: usize, name: &[u8]| match rows[row].object().unwrap().iter().find(|(key, _)| key.equals_ascii(name)) {
            Some((_, Ir::Text(value))) => value.as_unicode().unwrap(),
            other => panic!("{source}: {other:?}"),
        };
        assert_eq!(text(0, b"content"), "Edited", "{source}");
        assert!(text(1, b"file") == data, "{source}: {} units", text(1, b"file").len());
    }
}

#[tokio::test]
#[ignore = "requires the fresh model settings TypeScript Send capture"]
async fn live_model_settings_send_matches_fresh_typescript_oracle() {
    use openai_send_oracle_support::{assert_reopened_send, assert_request, replay_reply};
    let path = std::env::var_os("RISUNEST_MODEL_SETTINGS_SEND_ORACLE").expect("fresh model settings capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "flags-ollama", "flags-cloud", "override-openai", "override-responses", "override-anthropic", "override-google",
        "override-mistral", "override-cohere", "override-custom", "missing-openai", "missing-responses", "flags-anthropic",
        "flags-cloud-chat", "flags-cloud-responses", "flags-cloud-anthropic", "override-kobold", "override-novelai", "override-legacy",
    ]);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = db["root"]["openAIKey"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"));
        let expected = case["requests"].as_array().unwrap();
        let server = serve(expected.iter().map(|request| replay_reply(&request["reply"])).collect()).await;
        let mut database = db["root"].clone();
        database["botPresets"] = json!([db["preset"]]);
        database["characters"] = json!([db["character"]]);
        database["ollamaURL"] = json!(server.origin);
        let local = |url: &Value| {
            let path = url.as_str().unwrap().strip_prefix("https://synthetic-settings.invalid/").unwrap();
            json!(format!("{}/{path}", server.origin))
        };
        database["botPresets"][0]["forceReplaceUrl"] = local(&db["preset"]["forceReplaceUrl"]);
        if id == "override-custom" { database["customModels"][0]["url"] = local(&db["root"]["customModels"][0]["url"]); }
        if id == "override-kobold" { database["botPresets"][0]["koboldURL"] = local(&db["preset"]["koboldURL"]); }
        let mut harness = setup_database(database);
        harness.intent.host = Some(page_host());
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        if matches!(id, "flags-ollama" | "flags-cloud") {
            if let Some(agent) = expected[0]["headers"]["user-agent"].as_str() { harness.host = OwnerHost::new(agent).unwrap(); }
        }
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        match id {
            "flags-cloud" | "flags-cloud-chat" | "flags-cloud-responses" | "flags-cloud-anthropic" => ready.set_cloud_test_origin(&server.origin),
            "override-novelai" => ready.set_novelai_test_origin(&server.origin),
            "override-legacy" => ready.set_legacy_instruct_test_origin(&server.origin),
            _ => {}
        }
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected.len(), "{id}: {execution:?}");
        if matches!(id, "missing-openai" | "missing-responses") {
            assert_eq!(phase(&execution), Phase::Failed);
            let message = execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap();
            assert_eq!(String::from_utf16_lossy(message), case["thrown"], "{id}");
            assert_eq!(harness.messages(), before);
            continue;
        }
        assert_eq!(requests.len(), 1, "{id}");
        let origin = reqwest::Url::parse(expected[0]["url"].as_str().unwrap()).unwrap().origin().ascii_serialization();
        let mut wire = expected[0].clone();
        if matches!(id, "override-anthropic" | "flags-anthropic" | "flags-cloud-anthropic") {
            // Only the browser fetch asks Anthropic for direct browser access.
            let name = "anthropic-dangerous-direct-browser-access";
            assert_eq!(wire["headers"].as_object_mut().unwrap().remove(name), Some(json!("true")), "{id}");
            assert_eq!(requests[0].header(name), None, "{id}");
        }
        assert_request(&requests[0], &wire, &origin, id);
        assert_reopened_send(&harness, &ticket, &execution, case, key);
    }
}

pub(super) fn buffered_oracle(definitions: &[u8], expected: &[u8]) -> (Value, Value) {
    use sha2::{Digest, Sha256};
    let oracle: Value = serde_json::from_slice(expected).unwrap();
    assert_eq!(oracle["fixtureSha256"], hex::encode(Sha256::digest(definitions)));
    let definitions: Value = serde_json::from_slice(definitions).unwrap();
    assert_eq!(definitions["schema"], oracle["schema"]);
    assert_eq!(definitions["cases"].as_array().unwrap().len(), oracle["cases"].as_array().unwrap().len());
    (definitions, oracle)
}

pub(super) fn buffered_oracle_database(first: &Value, result: &Value, origin: &str) -> Value {
    let mut database = first["database"]["root"].clone();
    let root = database.as_object_mut().expect("first capture contains the common root");
    let changes = &result["database"]["rootChanges"];
    if let Some(removed) = changes["removed"].as_array() {
        for key in removed { root.remove(key.as_str().unwrap()); }
    }
    if let Some(set) = changes["set"].as_object() { root.extend(set.clone()); }
    let mut preset = result["database"]["preset"].clone();
    for url in [&mut database["forceReplaceUrl"], &mut preset["forceReplaceUrl"]] {
        if let Some(text) = url.as_str() { *url = json!(text.replace("{origin}", origin)); }
    }
    database["botPresets"] = json!([preset]);
    database["characters"] = json!([result["database"]["character"]]);
    database
}

#[tokio::test]
async fn buffered_continue_matches_stock_send_chat() {
    let oracle: Value = serde_json::from_slice(include_bytes!("../../../tests/fixtures/native-generation/buffered-continue.json")).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "gpt4o", "reverse-user", "reverse-blank", "reverse-empty", "reverse-cbs", "default", "responses", "openrouter", "nanogpt", "deepseek",
        "deepinfra", "anthropic", "reverse-claude", "custom-claude", "bedrock", "gemini", "vertex", "detached", "mistral", "cohere",
        "ollama-cloud", "ollama-cloud-chat", "ollama-cloud-responses", "ollama-cloud-messages", "kobold", "ooba", "mancer", "horde",
        "novelai", "novellist", "instruct", "echo", "ollama-hosted",
    ]);
    replay_continue_cases(cases, false).await;
}

#[tokio::test]
async fn buffered_auto_continue_matches_stock_send_chat() {
    let oracle: Value = serde_json::from_slice(include_bytes!("../../../tests/fixtures/native-generation/buffered-auto-continue.json")).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "gpt4o", "reverse-user", "responses", "openrouter", "nanogpt", "deepseek", "deepinfra", "anthropic", "reverse-claude",
        "custom-claude", "bedrock", "gemini", "vertex", "detached", "mistral", "cohere", "ollama-cloud", "ollama-cloud-chat",
        "ollama-cloud-responses", "ollama-cloud-messages", "kobold", "ooba", "mancer", "horde", "novelai", "novellist", "instruct", "echo", "ollama-hosted",
    ]);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        assert_eq!(case["rounds"].as_array().unwrap().len(), if id == "gpt4o" { 3 } else { 2 }, "{id}");
    }
    replay_continue_cases(cases, false).await;
}

#[tokio::test]
async fn streamed_continue_matches_stock_send_chat_and_stop() {
    let oracle: Value = serde_json::from_slice(include_bytes!("../../../tests/fixtures/native-generation/streamed-continue.json")).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    assert!(cases.iter().any(|case| case["id"] == "output-ollama-hosted" && case["automatic"] == false));
    for family in ["gpt4o", "reverse-user", "responses", "anthropic", "gemini", "ollama-cloud", "ollama-hosted"] {
        assert!(cases.iter().any(|case| case["id"] == family && case["automatic"] == false), "{family}");
        if family != "reverse-user" {
            let id = format!("auto-{family}");
            let auto = cases.iter().find(|case| case["id"] == id && case["automatic"] == true).expect(&id);
            assert_eq!(auto["rounds"].as_array().unwrap().len(), if family == "gpt4o" { 3 } else { 2 }, "{id}");
        }
    }
    replay_continue_cases(cases, true).await;
}

async fn replay_continue_cases(cases: &[Value], streamed: bool) {
    use futures::FutureExt;
    use std::panic::AssertUnwindSafe;

    let mut failed = Vec::new();
    for case in cases {
        for stop in [false, true] {
            if stop && (!streamed || case["automatic"] == true) { continue; }
            if AssertUnwindSafe(replay_continue(&cases[0], case, streamed, stop)).catch_unwind().await.is_err() {
                failed.push((case["id"].clone(), stop));
            }
        }
    }
    assert!(failed.is_empty(), "failed Continue cases: {failed:?}");
}

async fn replay_continue(first: &Value, case: &Value, streamed: bool, stop: bool) {
    use super::{inputs::SendMode, operation::FollowUp};

    let id = case["id"].as_str().unwrap();
    let family = id.strip_prefix("auto-").or_else(|| id.strip_prefix("output-")).unwrap_or(id);
    let output = id == "output-ollama-hosted";
    let terminal = (stop || output).then(|| Arc::new(Notify::new()));
    let automatic = if streamed { case["automatic"].as_bool().unwrap() } else { case.get("rounds").is_some() };
    let rounds = case["rounds"].as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(case));
    let mut replies = Vec::new();
    let _vertex = if id == "vertex" {
        replies.push(vertex_send::minted("synthetic-continue-token"));
        Some(vertex_send::VERTEX_SENDS.lock().await)
    } else { None };
    for round in rounds {
        if id == "horde" {
            replies.push(Reply::Respond { status: "202 Accepted", body: br#"{"id":"synthetic-job"}"#.to_vec() });
        }
        if streamed {
            let wire = round["reply"].as_str().unwrap();
            let steps = if let Some(terminal) = &terminal {
                let partial = round["partial"].as_str().unwrap();
                let rest = wire.strip_prefix(partial).unwrap();
                vec![(partial.as_bytes().to_vec(), None), (rest.as_bytes().to_vec(), Some(terminal.clone()))]
            } else { vec![(wire.as_bytes().to_vec(), None)] };
            replies.push(if matches!(family, "ollama-hosted" | "ollama-cloud") { Reply::Stream(steps) }
                else { Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false } });
        } else if id != "echo" {
            replies.push(Reply::Respond { status: "200 OK", body: serde_json::to_vec(&round["reply"]).unwrap() });
        }
    }
    let server = serve(replies).await;
    let origin = &server.origin;
    let mut db = buffered_oracle_database(first, case, origin);
    if !streamed { db["characters"][0] = first["database"]["character"].clone(); }
    if let Some(tail) = case["database"].get("tail") {
        *db["characters"][0]["chats"][0]["message"].as_array_mut().unwrap().last_mut().unwrap() = tail.clone();
    }
    let local = |url: &Value| {
        let path = url.as_str().unwrap().strip_prefix("https://synthetic-preview.invalid/").unwrap();
        json!(format!("{origin}/{path}"))
    };
    match family {
        "ollama-hosted" => db["ollamaURL"] = json!(origin),
        "reverse-user" | "reverse-blank" | "reverse-empty" | "reverse-cbs" | "reverse-claude" =>
            db["botPresets"][0]["forceReplaceUrl"] = local(&db["botPresets"][0]["forceReplaceUrl"]),
        "custom-claude" => db["customModels"][0]["url"] = local(&db["customModels"][0]["url"]),
        "kobold" => db["botPresets"][0]["koboldURL"] = json!(origin),
        "ooba" | "mancer" => db["botPresets"][0]["textgenWebUIBlockingURL"] = json!(format!("{origin}/api")),
        "bedrock" => db["claudeAPIKey"] = json!(BEDROCK_KEY),
        "vertex" => db["vertexPrivateKey"] = json!(vertex_send::synthetic_key()),
        _ => {}
    }
    assert!(!super::inputs::truth(&db["googleClaudeTokenizing"]), "{id}");
    let mut harness = setup_database(db);
    let spoken = Arc::new(Mutex::new(Vec::new()));
    if streamed {
        harness.intent.host = Some(output_host(false));
        let sink = spoken.clone();
        harness.host = harness.host.clone().with_speech(Arc::new(move |text: String, streamed: bool| sink.lock().unwrap().push((text, streamed))));
    }
    let before = harness.messages();
    let mut parent = None;
    let mut continued = None;
    if !automatic {
        harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        continued = Some(before.last().unwrap()["chatId"].as_str().unwrap().to_owned());
    }
    let prefix = &before[..before.len() - usize::from(!automatic)];
    let mut request_index = usize::from(id == "vertex");
    for (index, round) in rounds.iter().enumerate() {
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let (ticket, streaming, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref())
            .unwrap_or_else(|error| panic!("{id} round {index}: admission failed: {error:?}"));
        assert_eq!(streaming, streamed, "{id}");
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        set_continue_origin(&mut ready, family, origin);
        let task = harness.execute(ready);
        if let Some(terminal) = &terminal {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            let visible = round["visible"].as_str().unwrap();
            // A display read requests the Lua preview before the final delta is released.
            live.read(Some(0), std::time::Duration::from_secs(20), None).await;
            assert_eq!(live.newest().as_deref(), Some(visible), "{id}");
            if output { assert_eq!(harness.conversation()["scriptstate"], round["partialScriptstate"], "{id}"); }
            if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            else { terminal.notify_one(); }
        }
        let execution = finish(task).await;
        let requests = server.requests();
        let count = match id { "echo" => 0, "horde" => 2, _ => 1 };
        assert_eq!(requests.len(), request_index + count, "{id} round {index}: {execution:?}");
        if id != "echo" {
            let request = &requests[request_index];
            assert_eq!(request.method, "POST", "{id}");
            if automatic || streamed {
                assert_eq!(std::str::from_utf8(&request.body).unwrap(), round["body"].as_str().unwrap(), "{id} round {index}");
            } else {
                let mut body: Value = serde_json::from_slice(&request.body).unwrap();
                body.as_object_mut().unwrap().retain(|field, _| matches!(field.as_str(),
                    "messages" | "system" | "contents" | "system_instruction" | "systemInstruction" | "input" | "instructions"
                    | "prompt" | "text" | "message" | "chat_history" | "preamble" | "n"));
                assert_eq!(body, case["request"], "{id}");
            }
        }
        request_index += count;
        let expected_phase = if stop { Phase::Cancelled } else { Phase::Completed };
        assert_eq!(phase(&execution), expected_phase, "{id} round {index}: {execution:?}");
        let mut reopened = harness.store.open_native_job_store().unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.phase, expected_phase, "{id}");
        assert_eq!(status.ticket, ticket, "{id}");
        assert_eq!(status.continued_message_id, continued, "{id}");
        let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let rows = stored["message"].as_array().unwrap();
        assert_eq!(rows.len(), prefix.len() + 1, "{id}");
        assert_eq!(&rows[..prefix.len()], prefix, "{id}");
        let row = rows.last().unwrap();
        if streamed && continued.is_some() {
            assert_eq!(row["chatId"].as_str(), continued.as_deref(), "{id}");
            assert_ne!(row["chatId"], status.message_id, "{id}");
        } else {
            assert_eq!(row["chatId"], status.message_id, "{id}");
            assert_eq!(row["generationInfo"]["generationId"], row["chatId"], "{id}");
            assert!(!status.message_id.is_empty() && Some(&status.message_id) != continued.as_ref(), "{id}");
        }
        let receipt = execution.output.as_ref().expect("persisted Continue receipt");
        assert_eq!(receipt.output_hash, risunest_sync_wire::hash(row["data"].as_str().unwrap().as_bytes()), "{id}");
        if output {
            let expected = if stop { &round["partialScriptstate"] } else { &case["stored"]["scriptstate"] };
            assert_eq!(&stored["scriptstate"], expected, "{id} stop={stop}");
            let (mut original, mut continued) = (before.last().unwrap().clone(), row.clone());
            original["data"] = if stop { round["visible"].clone() } else { round["data"].clone() };
            // The reply that extends the message brings its own information.
            assert_eq!(row["generationInfo"]["generationId"], status.message_id, "{id} stop={stop}");
            assert!(row["promptInfo"].is_object(), "{id} stop={stop}");
            for message in [&mut original, &mut continued] {
                for field in ["generationInfo", "promptInfo"] { message.as_object_mut().unwrap().shift_remove(field); }
            }
            assert_eq!(continued, original, "{id} stop={stop}");
            if stop { assert!(spoken.lock().unwrap().is_empty(), "{id}"); }
        }
        if stop {
            assert_eq!(row["data"], round["visible"], "{id}");
            assert_eq!(row["role"], before.last().unwrap()["role"], "{id}");
            assert_eq!(status.follow_up, None, "{id}");
            continue;
        }
        if streamed {
            assert_eq!(std::mem::take(&mut *spoken.lock().unwrap()), [(round["raw"].as_str().unwrap().to_owned(), true)], "{id} round {index}");
        }
        if automatic || streamed {
            assert_eq!(row["data"], round["data"], "{id} round {index}");
        }
        if index + 1 == rounds.len() {
            assert_eq!(status.follow_up, None, "{id}");
            let expected = &case["stored"];
            assert_eq!(expected["count"], rows.len(), "{id}");
            if !automatic || streamed { assert_eq!(expected["replaced"], row["chatId"].as_str() != continued.as_deref(), "{id}"); }
            for field in ["role", "data", "futureMessage", "responseVariants"] {
                assert_eq!(row.get(field), expected.get(field), "{id}: {field}");
            }
        } else {
            let Some(FollowUp::Continue { used_continue_tokens, unfinished }) = status.follow_up
                else { panic!("{id} round {index}: missing follow-up"); };
            assert_eq!(round["usedContinueTokens"], used_continue_tokens, "{id} round {index}");
            assert_eq!(round["unfinished"], unfinished, "{id} round {index}");
            harness.intent.mode = SendMode::Continue { used_continue_tokens };
            parent = Some(ticket);
            continued = Some(row["chatId"].as_str().unwrap().to_owned());
        }
    }
}

fn set_continue_origin(ready: &mut ReadyOllama, id: &str, origin: &str) {
    match id {
        "gpt4o" | "default" => ready.set_openai_direct_test_url(format!("{origin}/v1/chat/completions")),
        "responses" => ready.set_openai_direct_test_url(format!("{origin}/v1/responses")),
        "openrouter" => ready.set_openrouter_test_origin(origin),
        "nanogpt" => ready.set_nanogpt_test_origin(origin),
        "deepseek" => ready.set_deepseek_test_origin(origin),
        "deepinfra" => ready.set_deepinfra_test_origin(origin),
        "anthropic" => ready.set_anthropic_test_url(format!("{origin}/v1/messages")),
        "bedrock" => ready.set_bedrock_test_origin(origin, 1_800_000_000_000),
        "gemini" | "detached" => ready.set_gemini_test_origin(origin),
        "vertex" => ready.set_vertex_test_origin(origin, 1_800_000_000_000),
        "mistral" => ready.set_mistral_test_origin(origin),
        "cohere" => ready.set_cohere_test_origin(origin),
        "ollama-cloud" | "ollama-cloud-chat" | "ollama-cloud-responses" | "ollama-cloud-messages" => ready.set_cloud_test_origin(origin),
        "horde" => { ready.set_horde_test_origin(origin); }
        "novelai" => ready.set_novelai_test_origin(origin),
        "novellist" => ready.set_novellist_test_origin(origin),
        "instruct" => ready.set_legacy_instruct_test_origin(origin),
        "reverse-user" | "reverse-blank" | "reverse-empty" | "reverse-cbs" | "reverse-claude" | "custom-claude" | "kobold" | "ooba" | "mancer" | "echo" | "ollama-hosted" => {}
        _ => panic!("unknown Continue case {id}"),
    }
}

fn assert_buffered_output(harness: &Harness, execution: &OwnerExecution, expected: &Value, id: &str) {
    if let Some(text) = expected["text"].as_str() {
        assert_eq!(phase(execution), Phase::Completed, "{id}: {execution:?}");
        let rows = harness.messages();
        assert_eq!(rows.len(), harness.message_count + 1, "{id}");
        let row = rows.last().unwrap();
        assert_eq!(row["data"], text, "{id}");
        for field in ["role", "saying", "promptInfo"] { assert_eq!(row[field], expected[field], "{id}: {field}"); }
        for field in ["model", "inputTokens", "outputTokens", "maxContext", "stopReason", "truncated", "tokenBreakdown"] {
            assert_eq!(row["generationInfo"][field], expected["generationInfo"][field], "{id}: {field}");
        }
        let receipt = execution.output.as_ref().expect("buffered reply receipt");
        assert_eq!(receipt.output_hash, risunest_sync_wire::hash(text.as_bytes()), "{id}");
    } else {
        assert!(execution.output.is_none(), "{id}");
        assert_eq!(harness.messages().len(), harness.message_count, "{id}");
    }
}

#[tokio::test]
async fn fallback_novel_bias_survives_model_switches_with_the_preset_tokenizer() {
    let rejected = || Reply::Respond { status: "400 Bad Request", body: br#"{"message":"Retry"}"#.to_vec() };
    let server = serve(vec![rejected(), rejected(), rejected(),
        Reply::Respond { status: "200 OK", body: br#"{"output":"Accepted."}"#.to_vec() }]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "preset":{"aiModel":"gpt4o","bias":[["Hello",1.5]],
            "fallbackModels":{"model":["novellist","gpt4o","novelai","novelai_kayra"]}},
        "root":{"requestRetrys":0,"openAIKey":"synthetic-openai-key","novellistAPI":"synthetic-list-key","novelai":{"token":"synthetic-novel-key"}}
    }));
    let mut ready = harness.ready().await;
    ready.set_fallback_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let bodies: Vec<Value> = server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect();
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[0]["logit_bias"], "Hello");
    assert_eq!(bodies[0]["logit_bias_values"], "1.5");
    assert_eq!(bodies[1]["logit_bias"], json!({"13225":1.5}));
    for (body, model) in bodies[2..].iter().zip(["clio-v1", "kayra-v1"]) {
        assert_eq!(body["model"], model);
        assert_eq!(body["parameters"]["logit_bias_exp"], json!([{
            "sequence":[13225], "bias":1.5, "ensure_sequence_finish":false, "generate_once":true
        }]));
    }
    assert_eq!(harness.messages().last().unwrap()["data"], "Accepted.");
}

#[tokio::test]
async fn fallback_bias_errors_wait_for_the_selected_provider_and_its_hook() {
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    use std::time::Duration;

    // Chat rejects the empty strong ban. NovelAI encodes it normally, then rejects the special token.
    for (echo, second, third, expected) in [
        ("Ready.", "novelai", "gpt4o", None),
        (" ", "novelai", "gpt4o", failure("tokenizer", Some("disallowed_special_token"), Some("request"))),
        (" ", "gpt4o", "novelai", failure("invalid", Some("strong-ban-text"), Some("request"))),
    ] {
        let server = serve(vec![]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "preset":{"aiModel":"gpt4o","bias":[["",-101],["<|endoftext|>",1.5]],
                "fallbackModels":{"model":["echo_model",second,third]},"fallbackWhenBlankResponse":true},
            "root":{"echoMessage":echo,"echoDelay":0,"requestRetrys":0,
                "openAIKey":"synthetic-openai-key","novelai":{"token":"synthetic-novel-key"}}
        }));
        if expected.is_some() {
            harness.intent.host.as_mut().unwrap().plugins = Some(PluginCapture {
                settled: true, replacer_before_request: 1, ..Default::default()
            });
        }
        let mut ready = harness.ready().await;
        ready.set_fallback_test_origin(&server.origin);
        if let Some(expected) = expected {
            let before = harness.messages();
            let ticket = ready.ticket().clone();
            let port = Arc::<HostPort>::default();
            ready.attach_host_port(|| Some(port.clone()));
            let task = harness.execute(ready);
            let consumer = uuid::Uuid::new_v4();
            for model in ["echo_model", second] {
                let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
                let HostExchange::Call { id, .. } = call else { panic!("missing beforeRequest for {model}") };
                assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "replacerBeforeRequest");
                let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
                port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
            }
            let execution = finish(task).await;
            assert_eq!(phase(&execution), Phase::Failed, "{second}: {execution:?}");
            assert_eq!(execution.diagnostic.unwrap().failure, expected, "{second}");
            assert_eq!(harness.evidence(&ticket).failure, Some(expected));
            assert_eq!(harness.messages(), before);
        } else {
            let execution = finish(harness.execute(ready)).await;
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.messages().last().unwrap()["data"], echo);
        }
        assert!(server.requests().is_empty(), "unexpected provider request after Echo {echo:?} with {second}");
    }
}

#[tokio::test]
async fn fallback_send_matches_the_typescript_owner_oracle() {
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    use openai_send_oracle_support::{assert_reopened_send, assert_request};
    use std::time::Duration;

    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/fallback-send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/fallback-send.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 9);
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(cases) {
        let id = record["id"].as_str().unwrap();
        assert_eq!(definition["id"], id);
        let result = &record["result"];
        let expected = result["requests"].as_array().unwrap();
        let server = serve(expected.iter().map(|request| {
            let reply = &request["reply"];
            let status = match reply["status"].as_u64().unwrap() {
                200 => "200 OK", 400 => "400 Bad Request", other => panic!("{id}: unexpected status {other}"),
            };
            Reply::Respond { status, body: reply["body"].as_str().unwrap().as_bytes().to_vec() }
        }).collect()).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        database["botPresets"][0]["forceReplaceUrl"] = json!(format!("{}/unused", server.origin));
        let mut harness = setup_database(database);
        let hooks = result["hooks"].as_array().unwrap();
        if !hooks.is_empty() {
            let mut capture = output_host(false);
            capture.plugins = Some(PluginCapture { settled: true, replacer_before_request: 1, ..Default::default() });
            harness.intent.host = Some(capture);
        }
        let mut ready = harness.ready().await;
        ready.set_fallback_test_origin(&server.origin);
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        for (index, hook) in hooks.iter().enumerate() {
            let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            let HostExchange::Call { id: call_id, .. } = call else { panic!("{id}: missing hook {index}"); };
            let mut wire = serde_json::to_value(&call).unwrap();
            assert_eq!(wire["call"]["kind"], "replacerBeforeRequest", "{id}");
            assert_eq!(wire["call"]["mode"], hook["mode"], "{id}");
            assert_eq!(server.requests().len(), index, "{id}");
            let prompt = &mut wire["call"]["messages"];
            let last = prompt.as_array_mut().unwrap().last_mut().unwrap();
            assert_eq!(last["content"], hook["input"], "{id}: hook {index}");
            last["content"] = hook["output"].clone();
            let answer = serde_json::from_value(json!({ "id": call_id, "index": 0, "last": true,
                "text": json!({"ok":true, "value":prompt}).to_string() })).unwrap();
            assert!(matches!(port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap(), HostExchange::Idle));
        }
        let execution = finish(task).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected.len(), "{id}: {execution:?}");
        // A model claims its turn before its request is sent, also when no request can be built for it.
        let turns = requests.len() + usize::from(result["thrown"].is_string());
        assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts as usize, turns, "{id}");
        for (request, wire) in requests.iter().zip(expected) {
            let origin = reqwest::Url::parse(wire["url"].as_str().unwrap()).unwrap().origin().ascii_serialization();
            assert_request(request, wire, &origin, id);
        }
        if result["returned"] == true {
            let mut case = result.clone();
            case["id"] = json!(id);
            assert_reopened_send(&harness, &ticket, &execution, &case, "synthetic-openai-key");
        } else if let Some(thrown) = result["thrown"].as_str() {
            // No request can be built for the last model. The send fails there, after the requests of the models before it.
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert_eq!(harness.conversation()["message"], result["database"]["character"]["chats"][0]["message"], "{id}");
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            let field = diagnostic.failure.detail.as_deref();
            if id == "unbuilt-setting" {
                // The page names the setting instead of the `TypeError`.
                assert!(thrown.contains("db.NAIsettings.seperator"), "{thrown}");
                assert_eq!((diagnostic.failure.category.as_str(), field), ("unsupported", Some("novelAiFormat")));
                assert!(diagnostic.message.is_none());
            } else {
                assert_eq!(String::from_utf16(diagnostic.message.as_ref().unwrap()).unwrap(), thrown, "{id}");
            }
        } else {
            // The page inserts the error row using the failed owner's diagnostic and generation information.
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert_eq!(harness.conversation()["message"], result["database"]["character"]["chats"][0]["message"], "{id}");
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            let text = String::from_utf16(diagnostic.message.as_ref().unwrap()).unwrap();
            assert_eq!(format!("```risuerror\n{text}\n```"), result["output"]["text"], "{id}");
            let info = execution.error_info.as_ref().unwrap();
            assert!(info.returned_failure, "{id}");
            let expected = &result["output"]["generationInfo"];
            assert_eq!(json!(info.model), expected["model"], "{id}");
            assert_eq!(json!(info.input_tokens), expected["inputTokens"], "{id}");
            assert_eq!(json!(info.output_tokens), expected["outputTokens"], "{id}");
            assert_eq!(json!(info.max_context), expected["maxContext"], "{id}");
        }
    }

    for continuing in [false, true] { check_fallback_schema_after_hook(continuing).await; }
}

async fn check_fallback_schema_after_hook(continuing: bool) {
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    use std::time::Duration;

    // A blank Cohere reply switches to a schema-capable target. Each hook saves a different key.
    let release = Arc::new(Notify::new());
    let server = serve(vec![
        gated(&release, Reply::Respond { status: "200 OK", body: br#"{"text":" ","finish_reason":"COMPLETE"}"#.to_vec() }),
        Reply::Respond { status: "200 OK", body: br#"{"choices":[{"message":{"role":"assistant","content":"{\"answer\":\"Selected.\"}"}}]}"#.to_vec() },
    ]).await;
    let mut messages = text_fixture()["messages"].clone();
    messages[0]["data"] = json!("original");
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"openAIKey":"synthetic-openai-key","cohereAPIKey":"synthetic-cohere-key","requestRetrys":0},
        "preset":{"aiModel":"gpt4o","fallbackModels":{"model":["cohere-command-r","gpt4o"]},"fallbackWhenBlankResponse":true,
            "jsonSchemaEnabled":true,"jsonSchema":"interface Reply {\n{{getvar::field}}: string\n{{previouschatlog::0}}: string\n}","extractJson":"{{getvar::field}}"},
        "messages":messages,
        "conversation":{"scriptstate":{"$field":"initial"}}
    }));
    if continuing { harness.intent.mode = super::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
    harness.intent.host.as_mut().unwrap().plugins = Some(PluginCapture { settled: true, replacer_before_request: 1, ..Default::default() });
    let mut ready = harness.ready().await;
    ready.set_fallback_test_origin(&server.origin);
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    for (index, field) in ["first", "answer"].into_iter().enumerate() {
        let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { panic!("missing beforeRequest for {field}"); };
        assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "replacerBeforeRequest");
        assert!(port.authorizes_request_patch(consumer, id.0));
        assert_eq!(server.requests().len(), index);
        let issued = harness.store.generation_execution(&ticket).unwrap().unwrap();
        let owner = owner::request_patch_owner(&owner::scope(&harness.store).unwrap(), &ticket, &issued.lifecycle_id).unwrap();
        let patch = generation::GenerationRequestPatch {
            request_id: uuid::Uuid::new_v4().to_string(), expected_revision: harness.store.revision().unwrap(),
            character_id: "character".into(), conversation_id: "conversation".into(), conversations: vec![],
            unit_mutations: vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: json!({"$field":field}),
            }],
        };
        harness.store.generation_request_patch(&owner, patch).unwrap();
        let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
        assert!(matches!(port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap(), HostExchange::Idle));
        if index == 0 {
            server.seen().await;
            assert_eq!(harness.store.active_revision_readers(), 0);
            let mut row = harness.messages()[0].clone();
            row["data"] = json!("updated");
            harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange {
                character_id: "character".into(), conversation_id: "conversation".into(), start: 0, delete_count: 1,
                messages: vec![row], conversation: None, configured_index: None, patch: None,
            }]), ..Default::default() });
            release.notify_one();
        }
    }
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/v1/chat");
    assert_eq!(requests[1].path, "/v1/chat/completions");
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body["response_format"]["json_schema"]["schema"]["properties"],
        json!({"answer":{"type":"string"},"original":{"type":"string"}}));
    let saved = harness.conversation();
    assert_eq!(saved["message"][0]["data"], "updated");
    assert_eq!(saved["scriptstate"]["$field"], "answer");
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(rows.len(), harness.message_count + usize::from(!continuing));
    assert_eq!(rows.last().unwrap()["data"], if continuing { "Second question. Selected." } else { "Selected." });
}

#[tokio::test]
async fn buffered_openai_reserved_send_matches_the_typescript_request_oracle() {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    for record in oracle["cases"].as_array().unwrap() {
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let server = serve(vec![openai_oracle_reply(&json!({"kind":"completion","content":"Synthetic reply."}))]).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        // Provider selection comes from the stored preset, even when the root mirror is stale.
        database["aiModel"] = json!("ollama-hosted");
        database["customAPIFormat"] = json!(2);
        let mut harness = setup_database(database);
        let ready = harness.ready().await;
        assert!(server.requests().is_empty(), "{id}: preparing sent a request");
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        let wire = &result["wire"];
        let request = &requests[0];
        assert_eq!(Some(request.method.as_str()), wire["method"].as_str(), "{id}");
        assert_eq!(Some(request.path.as_str()), wire["path"].as_str(), "{id}");
        assert_eq!(request.body, wire["body"].as_str().unwrap().as_bytes(), "{id}");
        let headers = wire["headers"].as_array().unwrap();
        for pair in headers {
            assert_eq!(request.header(pair[0].as_str().unwrap()), pair[1].as_str(), "{id}");
        }
        let authorization = headers.iter().find(|pair| pair[0] == "authorization").and_then(|pair| pair[1].as_str());
        assert_eq!(request.header("authorization"), authorization, "{id}");
        assert_buffered_output(&harness, &execution, &result["output"], id);
    }
}

#[tokio::test]
async fn streamed_openai_reserved_send_uses_one_dispatch_and_closes_the_live_output() {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    let expected_wire: Value = serde_json::from_str(record["wire"]["body"].as_str().unwrap()).unwrap();
    let frame = |text: &str| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"content":text}}]})).into_bytes();
    for completion in ["complete", "stop", "interrupted-headers", "missing-type", "rejected-type"] {
        let terminal = Arc::new(Notify::new());
        let stop = completion == "stop";
        let interrupted = completion == "interrupted-headers";
        let missing_type = completion == "missing-type";
        let rejected_type = completion == "rejected-type";
        let mut tail = frame(" response.");
        tail.extend_from_slice(b"data: [DONE]\n\n");
        let steps = vec![(frame("Synthetic partial"), None), (tail, Some(terminal.clone()))];
        let sse = Some("text/event-stream");
        let replies = if interrupted || missing_type {
            vec![
                Reply::EventStream { content_type: if missing_type { None } else { sse }, steps: Vec::new(), interrupted },
                Reply::EventStream { content_type: sse, steps: vec![(frame("Unexpected retry"), None)], interrupted: false },
            ]
        } else if rejected_type {
            vec![
                Reply::EventStream { content_type: Some("text/plain"), steps: vec![(b"Rejected stream".to_vec(), None)], interrupted: false },
                Reply::EventStream { content_type: sse, steps, interrupted: false },
            ]
        } else {
            vec![Reply::EventStream { content_type: sse, steps, interrupted: false }]
        };
        let server = serve(replies).await;
        let mut database = buffered_oracle_database(record, record, &server.origin);
        database["useStreaming"] = json!(true);
        database["requestRetrys"] = json!(2);
        let mut harness = setup_database(database);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if !interrupted && !missing_type {
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            assert_eq!(&*live_text(&live).await, "Synthetic partial", "{completion}");
            if stop {
                service::cancel_generation(&mut harness.store, &ticket).unwrap();
            } else {
                terminal.notify_one();
            }
        }
        let execution = finish(task).await;
        let requests = server.requests();
        let attempts = if rejected_type { 2 } else { 1 };
        assert_eq!(requests.len(), attempts, "{completion}: {execution:?}");
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["stream"], true, "{completion}");
        assert_eq!(body["model"], expected_wire["model"], "{completion}");
        assert!(requests.iter().all(|request| request.body == requests[0].body), "{completion}");
        assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts as usize, attempts, "{completion}");
        if interrupted || missing_type {
            assert_eq!(phase(&execution), Phase::Failed, "{completion}");
            assert_eq!(harness.messages().len(), harness.message_count, "{completion}");
        } else {
            assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{completion}");
            let expected = if stop { "Synthetic partial" } else { "Synthetic partial response." };
            let messages = harness.messages();
            assert_eq!(messages.len(), harness.message_count + 1, "{completion}");
            let row = messages.last().unwrap();
            let status = harness.store.generation_status(&ticket).unwrap();
            assert_eq!(row["chatId"], status.message_id, "{completion}");
            assert_eq!(row["role"], "char", "{completion}");
            assert_eq!(row["data"], expected, "{completion}");
            assert_eq!(row["generationInfo"]["model"], record["output"]["generationInfo"]["model"], "{completion}");
            let receipt = execution.output.unwrap_or_else(|| panic!("{completion}: missing output receipt"));
            assert_eq!(receipt.output_hash, risunest_sync_wire::hash(expected.as_bytes()), "{completion}");
            assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt), "{completion}");
        }
    }
}

#[tokio::test]
async fn streamed_openai_chat_runs_edit_output_only_for_a_published_snapshot() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    let code = r#"
        listenEdit("editOutput", function(id, value) return value .. "edited" end)
        function onOutput(id)
            setChatVar(id, "post", "[" .. getChatData(id, -1) .. "]")
        end
    "#;
    for (steps, expected) in [(vec![], ""), (vec![(b"data: [DONE]\n\n".to_vec(), None)], "edited")] {
        let server = serve(vec![Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false }]).await;
        let mut database = buffered_oracle_database(record, record, &server.origin);
        database["useStreaming"] = json!(true);
        database["characters"][0]["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],
            "effect":[{"type":"triggerlua","code":code}]}]);
        let mut harness = setup_database(database);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        assert_eq!(server.requests().len(), 1);
        let messages = harness.messages();
        assert_eq!(messages.len(), harness.message_count + 1);
        assert_eq!(messages.last().unwrap()["data"], expected);
        assert_eq!(harness.conversation()["scriptstate"]["$post"], format!("[{expected}]"));
        let receipt = execution.output.expect("committed Chat reply");
        assert_eq!(receipt.source_sequence, 2);
        assert_eq!(receipt.output_hash, risunest_sync_wire::hash(expected.as_bytes()));
        assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt));
    }
}

#[tokio::test]
async fn direct_openai_reservation_uses_the_stock_preset_and_persists_its_reply() {
    const AUTH: &str = "Bearer synthetic-direct-openai-owner-key";
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    let frame = |text: &str| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"content":text}}]})).into_bytes();
    for (model, wire_model, streaming, stop, completion_tokens) in [
        ("gpt-5.5", "gpt-5.5", true, false, true),
        ("gpt-5-mini", "gpt-5-mini", true, true, true),
        ("gpt41-mini", "gpt-4.1-mini", false, false, false),
    ] {
        let terminal = Arc::new(Notify::new());
        let reply = if streaming {
            let mut tail = frame(" reply.");
            tail.extend_from_slice(b"data: [DONE]\n\n");
            Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
                steps: vec![(frame("Synthetic"), None), (tail, Some(terminal.clone()))] }
        } else {
            Reply::Respond { status: "200 OK", body: super::openai_transport::tests::completion() }
        };
        let server = serve(vec![reply]).await;
        let mut database = buffered_oracle_database(record, record, &server.origin);
        database["aiModel"] = json!("reverse_proxy");
        database["openAIKey"] = json!(AUTH.strip_prefix("Bearer ").unwrap());
        database["useStreaming"] = json!(streaming);
        database["genTime"] = json!(1);
        database["reverseProxyOobaMode"] = json!(true);
        database["botPresets"][0]["aiModel"] = json!(model);
        database["botPresets"][0]["forceReplaceUrl"] = json!("https://synthetic-proxy.invalid/unused");
        database["botPresets"][0]["customProxyRequestModel"] = json!("synthetic-proxy-unused");
        database["botPresets"][0]["proxyKey"] = json!("synthetic-unused-proxy-key");
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        let target = format!("{}/v1/chat/completions", server.origin);
        ready.set_openai_direct_test_url(target);
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if streaming {
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            assert_eq!(&*live_text(&live).await, "Synthetic", "{model}");
            if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            else { terminal.notify_one(); }
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{model}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{model}");
        let request = &requests[0];
        assert_eq!(request.path, "/v1/chat/completions", "{model}");
        assert_eq!(request.header("authorization"), Some(AUTH), "{model}");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], wire_model, "{model}");
        assert_eq!(body["stream"], streaming, "{model}");
        assert_eq!(body["n"].as_u64().unwrap_or(1), 1, "{model}");
        let (present, absent, instruction_role) = if completion_tokens {
            ("max_completion_tokens", "max_tokens", "developer")
        } else { ("max_tokens", "max_completion_tokens", "system") };
        assert!(body[present].as_u64().is_some_and(|limit| limit > 0), "{model}");
        assert!(body.get(absent).is_none(), "{model}");
        assert!(body["messages"].as_array().unwrap().iter().any(|message| message["role"] == instruction_role), "{model}");
        let rows = harness.messages();
        assert_eq!(rows.len(), harness.message_count + 1, "{model}");
        let row = rows.last().unwrap();
        assert_eq!(row["generationInfo"]["model"], model, "{model}");
        assert_eq!(row["data"], if stop { "Synthetic" } else { "Synthetic reply." }, "{model}");
        assert_eq!(row["chatId"], harness.store.generation_status(&ticket).unwrap().message_id, "{model}");
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, phase(&execution), "{model}");
        let persisted = reopened.read_conversation("character", "conversation", None).unwrap().unwrap();
        assert_eq!(persisted.value["message"], json!(rows), "{model}");
        assert_eq!(server.requests().len(), 1, "{model}: reopening never sends again");
    }
}

// The stored output row with what each run draws replaced, as the TS oracle records it: the message ID, the times and
// the measured stage times. The candidates keep their stage 3 and 4 times.
fn multigen_row(row: &Value) -> Value {
    fn times(value: &mut Value) {
        match value {
            Value::Object(fields) => for (key, entry) in fields.iter_mut() {
                if key == "time" && entry.is_number() { *entry = json!("{time}"); } else { times(entry); }
            },
            Value::Array(items) => items.iter_mut().for_each(times),
            _ => {}
        }
    }
    fn measured(info: &mut Value, keys: &[&str]) {
        for key in keys {
            if info["stageTiming"][*key].is_number() { info["stageTiming"][*key] = json!("{measured}"); }
        }
    }
    let id = row["chatId"].as_str().unwrap();
    let mut value: Value = serde_json::from_str(&row.to_string().replace(id, "{chatId}")).unwrap();
    times(&mut value);
    measured(&mut value["generationInfo"], &["stage1", "stage2", "stage3", "stage4"]);
    if let Some(candidates) = value["responseVariants"]["candidates"].as_array_mut() {
        for candidate in candidates {
            for message in candidate["messages"].as_array_mut().unwrap() { measured(&mut message["generationInfo"], &["stage1", "stage2"]); }
        }
    }
    value
}

// Direct OpenAI chat with several choices sends `n` and stores the first choice with every choice as a response variant.
#[tokio::test]
async fn direct_openai_multiple_choices_store_the_typescript_response_variants() {
    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/multigen.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/multigen.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let choices: Vec<Value> = definition["choices"].as_array().unwrap().iter().enumerate()
            .map(|(index, content)| json!({"index":index,"message":{"role":"assistant","content":content},"finish_reason":"stop"})).collect();
        let server = serve(vec![Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() }]).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        // A multiline result keeps the same choices even when their script is banned on single replies.
        if id == "buffered-two-choices" { database["banCharacterset"] = json!(["Latin"]); }
        let mut harness = setup_database(database);
        let before = harness.messages();
        let hooks = result["hooks"].as_array();
        if hooks.is_some() { harness = plugin_editoutput::sampled(harness, 1, 0); }
        else { harness.intent.host = Some(output_host(false)); }
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let sink = spoken.clone();
        harness.host = harness.host.clone().with_speech(Arc::new(move |text: String, streamed: bool| sink.lock().unwrap().push((text, streamed))));
        let (ticket, .., preparation_only_bans, bans) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, None)
            .unwrap_or_else(|error| panic!("{id}: multiline must ignore a banned Latin script: {error:?}"));
        assert!(preparation_only_bans, "{id}: multiline must not watch script bans after preparation");
        if id == "buffered-two-choices" { assert_eq!(bans, ["Latin"]); }
        else { assert!(bans.is_empty(), "{id}"); }
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let execution = if let Some(hooks) = hooks {
            assert_eq!(hooks.len(), choices.len());
            let execution = plugin_editoutput::replay_multigen(&harness, ready, hooks).await;
            let speech: Vec<_> = spoken.lock().unwrap().iter().map(|(text, streamed)| {
                assert!(!streamed);
                text.clone()
            }).collect();
            assert_eq!(json!(speech), result["speech"], "{id}");
            execution
        } else { finish(harness.execute(ready)).await };
        assert_eq!(phase(&execution), if choices.is_empty() { Phase::Failed } else { Phase::Completed }, "{id}: {execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(json!({"model":body["model"],"stream":body["stream"],"n":body["n"]}), result["request"], "{id}");
        let rows = harness.messages();
        let reopened = PersistentStore::open(harness.directory.path()).unwrap();
        let persisted = reopened.read_conversation("character", "conversation", None).unwrap().unwrap();
        assert_eq!(persisted.value["message"], json!(rows), "{id}");
        if choices.is_empty() {
            assert_eq!(rows, before, "{id}");
            let diagnostic = execution.diagnostic.unwrap();
            assert_eq!(diagnostic.prefix, Some("httpError"), "{id}");
            let shown = format!("Error: error in request:{}", String::from_utf16_lossy(&diagnostic.message.unwrap()));
            assert_eq!(shown, result["alert"], "{id}");
        } else {
            assert_eq!(rows.len(), harness.message_count + 1, "{id}");
            assert_eq!(multigen_row(rows.last().unwrap()), result["row"], "{id}");
        }
    }
}

#[tokio::test]
async fn ordinary_send_posts_the_previewed_cbs_host_values() {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json"),
    );
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "ollama-cbs-host").unwrap()["result"];
    let server = serve(vec![reply(r#""Synthetic reply.""#, None)]).await;
    let mut database = buffered_oracle_database(&cases[0]["result"], result, &server.origin);
    database["ollamaURL"] = json!(server.origin);
    let mut harness = setup_database(database);
    harness.intent.host = Some(serde_json::from_value(result["host"].clone()).unwrap());
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/chat");
    assert_eq!(std::str::from_utf8(&requests[0].body).unwrap(), result["body"]["body"].to_string(), "ollama-cbs-host: wire");
}

#[tokio::test]
async fn ollama_parameters_match_the_typescript_send_oracle() {
    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/ollama-parameters/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/ollama-parameters/send.expected.json"),
    );
    let cases = oracle["cases"].as_array().unwrap();
    let first = &cases[0]["result"];
    for (definition, case) in definitions["cases"].as_array().unwrap().iter().zip(cases) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(definition["id"], id);
        let result = &case["result"];
        assert_eq!(result["requests"].as_array().unwrap().len(), 1, "{id}");
        let expected = &result["requests"][0];
        let body = expected["reply"]["body"].as_str().unwrap().as_bytes().to_vec();
        let server = serve(vec![if definition["streaming"] == true { Reply::Stream(vec![(body, None)]) }
            else { Reply::Respond { status: "200 OK", body } }]).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        database["ollamaURL"] = json!(server.origin);
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        if definition["local"] != true { ready.set_cloud_test_origin(&server.origin); }
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        let request = &requests[0];
        assert_eq!(request.method, expected["method"], "{id}");
        assert_eq!(request.path, expected["path"], "{id}");
        assert_eq!(std::str::from_utf8(&request.body).unwrap(), expected["body"], "{id}: wire body");
        let mut headers = expected["headers"].as_object().unwrap().clone();
        if id == "cloud-messages" {
            // The web oracle enables plain fetch. Native ignores that setting but still applies explicit headers.
            let browser_header = "anthropic-dangerous-direct-browser-access";
            assert_eq!(headers.remove(browser_header), Some(json!("true")), "{id}: web {browser_header}");
            assert_eq!(request.header(browser_header), None, "{id}: native {browser_header}");
        }
        for (name, value) in &headers {
            assert_eq!(request.header(name), value.as_str(), "{id}: header {name}");
        }
        for name in ["authorization", "x-api-key", "x-synthetic", "x-removed"] {
            if headers.get(name).is_none() { assert_eq!(request.header(name), None, "{id}: {name}"); }
        }
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
        assert_eq!(harness.messages().last().unwrap()["data"], result["output"], "{id}");
    }
}

#[tokio::test]
async fn custom_and_cloud_responses_send_the_previewed_body_and_store_the_reply() {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json"),
    );
    let cases = oracle["cases"].as_array().unwrap();
    for id in ["reverse-proxy-responses", "custom-openai-responses", "ollama-cloud-responses", "custom-openai", "proxy-ooba-openai"] {
        let result = &cases.iter().find(|case| case["id"] == id).unwrap()["result"];
        let responses = id.ends_with("-responses");
        let body = if responses {
            json!({"status":"completed","output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"Synthetic reply.","annotations":[]}]}]})
        } else { json!({"choices":[{"message":{"role":"assistant","content":"Synthetic reply."}}]}) };
        let server = serve(vec![Reply::Respond { status: "200 OK", body: serde_json::to_vec(&body).unwrap() }]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], result, &server.origin);
        let preview = &result["body"];
        let url = url::Url::parse(preview["url"].as_str().unwrap()).unwrap();
        let path = &url[url::Position::BeforePath..];
        let endpoint = format!("{}{path}", server.origin);
        let preset = &mut database["botPresets"][0];
        let model = preset["aiModel"].as_str().unwrap().to_owned();
        match model.as_str() {
            "reverse_proxy" if responses => preset["forceReplaceUrl"] = json!(format!("risu::{}/v1?region=test", server.origin)),
            "reverse_proxy" => preset["forceReplaceUrl"] = json!(endpoint),
            "ollama-cloud" => {}
            _ => database["customModels"][0]["url"] = json!(endpoint),
        }
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        if model == "ollama-cloud" { ready.set_cloud_test_origin(&server.origin); }
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        let request = &requests[0];
        assert_eq!(request.path, path, "{id}");
        assert_eq!(request.body, serde_json::to_vec(&preview["body"]).unwrap(), "{id}");
        for (name, value) in preview["headers"].as_object().unwrap() {
            assert_eq!(request.header(&name.to_ascii_lowercase()), Some(value.as_str().unwrap().trim()), "{id}: {name}");
        }
        let rows = harness.messages();
        let row = rows.last().unwrap();
        assert_eq!(row["data"], "Synthetic reply.", "{id}");
        if model.starts_with("xcustom:::") { assert_eq!(row["generationInfo"]["model"], model); }
        if id == "proxy-ooba-openai" { assert_eq!(row["generationInfo"]["model"], "custom-ooba"); }
    }
}

#[tokio::test]
async fn schema_send_matches_the_typescript_preview_and_persists_the_selected_text() {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json"),
    );
    let cases = oracle["cases"].as_array().unwrap();
    const PARTIAL: &str = r#"{"answer":"Synthetic"#;
    const COMPLETE: &str = "Synthetic reply.";
    for (id, stop) in [("openai-schema", false), ("openai-responses-schema", false), ("gemini-schema", false), ("openai-schema", true)] {
        let result = &cases.iter().find(|case| case["id"] == id).unwrap()["result"];
        let preview = &result["body"];
        let gemini = id == "gemini-schema";
        let streaming = id != "openai-responses-schema";
        let release = Arc::new(Notify::new());
        let reply = if streaming {
            let frame = |text: &str| {
                let event = if gemini { json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}) }
                    else { json!({"choices":[{"index":0,"delta":{"content":text}}]}) };
                format!("data: {event}\n\n").into_bytes()
            };
            let mut tail = frame(r#" reply."}"#);
            if !gemini { tail.extend_from_slice(b"data: [DONE]\n\n"); }
            Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
                steps: vec![(frame(PARTIAL), None), (tail, Some(release.clone()))] }
        } else {
            let body = json!({"status":"completed","output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":json!({"answer":COMPLETE}).to_string(),"annotations":[]}]}]});
            Reply::Respond { status: "200 OK", body: serde_json::to_vec(&body).unwrap() }
        };
        let server = serve(vec![reply]).await;
        let database = buffered_oracle_database(&cases[0]["result"], result, &server.origin);
        let mut harness = setup_database(database);
        let origin = url::Url::parse(&server.origin).unwrap();
        let mut ready = super::memory_http::OPENAI_MEMORY_LOOPBACK.scope(origin, harness.ready()).await;
        let url = url::Url::parse(preview["url"].as_str().unwrap()).unwrap();
        let path = &url[url::Position::BeforePath..];
        if gemini {
            ready.set_gemini_test_origin(&server.origin);
            ready.set_google_count_test_origin(&server.origin);
        } else {
            ready.set_openai_direct_test_url(format!("{}{path}", server.origin));
        }
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        if streaming {
            server.seen().await;
            assert_eq!(harness.store.active_revision_readers(), 0, "{id}");
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            // Incomplete JSON stays visible until the selected field can be extracted.
            assert_eq!(&*live_text(&live).await, PARTIAL, "{id}");
            if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            else { release.notify_one(); }
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{id}: {execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        assert_eq!(requests[0].path, path, "{id}");
        assert_eq!(requests[0].body, serde_json::to_vec(&preview["body"]).unwrap(), "{id}");
        let stored = harness.messages();
        let expected = if stop { PARTIAL } else { COMPLETE };
        assert_eq!(stored.len(), harness.message_count + 1, "{id}");
        assert_eq!(stored.last().unwrap()["data"], expected, "{id}");
        assert_eq!(execution.output.as_ref().unwrap().output_hash, risunest_sync_wire::hash(expected.as_bytes()), "{id}");
    }
}

#[tokio::test]
async fn direct_stock_responses_uses_reserved_buffered_and_streaming_owner_paths() {
    const KEY: &str = "synthetic-stock-responses-owner-key";
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    const REASON: &str = "Synthetic reasoning summary.";
    const COMPLETE: &str = "Synthetic Responses output.";
    const PARTIAL: &str = "Synthetic partial 한글 🦊.";
    let with_thoughts = |text| format!("<Thoughts>\n\n{REASON}\n\n</Thoughts>\n{text}");
    let frame = |value| format!("data: {value}\n\n").into_bytes();
    for (model, wire_model, effort, streaming, stop) in [
        ("gpt41-mini-response-api", "gpt-4.1-mini", None, false, false),
        ("gpt-5.5-response-api", "gpt-5.5", Some("xhigh"), false, false),
        ("gpt-5-mini-response-api", "gpt-5-mini", Some("high"), true, false),
        ("gpt-5.5-response-api", "gpt-5.5", Some("xhigh"), true, true),
    ] {
        let terminal = Arc::new(Notify::new());
        let mut output = vec![json!({"type":"message","role":"assistant","status":"completed","content":[
            {"type":"output_text","text":COMPLETE,"annotations":[]}
        ]})];
        if effort.is_some() {
            output.insert(0, json!({"type":"reasoning","summary":[{"type":"summary_text","text":REASON}]}));
        }
        let response = json!({"status":"completed","output":output});
        let reply = if streaming {
            Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false, steps: vec![
                (frame(json!({"type":"response.reasoning_summary_text.delta","delta":REASON})), None),
                (frame(json!({"type":"response.output_text.delta","delta":PARTIAL})), None),
                (frame(json!({"type":"response.completed","response":response})), Some(terminal.clone())),
            ] }
        } else {
            Reply::Respond { status: "200 OK", body: serde_json::to_vec(&response).unwrap() }
        };
        let server = serve(vec![reply]).await;
        let mut database = buffered_oracle_database(record, record, &server.origin);
        database["aiModel"] = json!("reverse_proxy");
        database["openAIKey"] = json!(KEY);
        database["useStreaming"] = json!(streaming);
        // Chat Completions reads these settings; the stock Responses request does not.
        database["cipherChat"] = json!(true);
        database["genTime"] = json!(2);
        database["applyAdditionalParamsToAll"] = json!(true);
        database["additionalParams"] = json!([["store","true"],["n","2"]]);
        database["botPresets"][0]["aiModel"] = json!(model);
        database["botPresets"][0]["reasonEffort"] = json!(3);
        database["botPresets"][0]["verbosity"] = json!(0);
        database["botPresets"][0]["forceReplaceUrl"] = json!("https://synthetic-proxy.invalid/ignored");
        database["botPresets"][0]["proxyKey"] = json!("synthetic-unused-proxy-key");
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/responses", server.origin));
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if streaming {
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            let expected = with_thoughts(PARTIAL);
            wait_for_live_text(&live, |text| text == expected.as_str()).await;
            if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            else { terminal.notify_one(); }
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{model}, stop={stop}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1/responses");
        assert_eq!(requests[0].header("authorization"), Some(format!("Bearer {KEY}").as_str()));
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["model"], wire_model);
        assert_eq!(body["stream"], streaming);
        assert_eq!(body["store"], false);
        if let Some(effort) = effort {
            assert_eq!(body["reasoning"], json!({"effort":effort,"summary":"auto"}), "{model}");
            assert_eq!(body["text"], json!({"verbosity":"low"}), "{model}");
        } else {
            assert!(body.get("reasoning").is_none() && body.get("text").is_none(), "{model}");
        }
        assert!(body["input"].as_array().is_some_and(|items| !items.is_empty()));
        assert!(body.get("n").is_none() && body.get("messages").is_none());
        let rows = harness.messages();
        assert_eq!(rows.len(), harness.message_count + 1);
        let row = rows.last().unwrap();
        assert_eq!(row["generationInfo"]["model"], model);
        let expected = if effort.is_some() { with_thoughts(if stop { PARTIAL } else { COMPLETE }) } else { COMPLETE.to_owned() };
        assert_eq!(row["data"], expected, "{model}, stop={stop}");
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, phase(&execution));
        let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap();
        assert_eq!(stored.value["message"], json!(rows));
        assert_eq!(reopened.read_root(None).unwrap().value["cipherChat"], true);
        assert_eq!(server.requests().len(), 1);
    }
}

fn openai_oracle_reply(value: &Value) -> Reply {
    let status = match value["status"].as_u64().unwrap_or(200) {
        200 => "200 OK", 400 => "400 Bad Request", 401 => "401 Unauthorized", 429 => "429 Too Many Requests",
        500 => "500 Internal Server Error", 503 => "503 Service Unavailable", other => panic!("unexpected status {other}"),
    };
    let body = match value["kind"].as_str().unwrap() {
        "completion" => {
            let mut message = json!({"role":"assistant", "content":value["content"]});
            if let Some(reasoning) = value.get("reasoning") { message["reasoning_content"] = reasoning.clone(); }
            json!({"choices":[{"message":message,"finish_reason":"stop"}]}).to_string().into_bytes()
        }
        "json" => value["body"].to_string().into_bytes(),
        "error" => json!({"error":{"message":value["message"]}}).to_string().into_bytes(),
        "text" => value["body"].as_str().unwrap().as_bytes().to_vec(),
        "empty" => Vec::new(),
        other => panic!("unexpected response kind {other}"),
    };
    Reply::Respond { status, body }
}

#[tokio::test]
async fn buffered_openai_reserved_send_matches_the_typescript_owner_oracle() {
    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/owner-response.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/owner-response.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        assert_eq!(definition["id"], record["id"]);
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let count = result["requests"]["count"].as_u64().unwrap() as usize;
        let cancelled = definition["action"] == "cancel-held";
        let replies = if cancelled { vec![Reply::HoldBody(b"{".to_vec())] } else {
            let scripted = definition["replies"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            (0..count).map(|index| openai_oracle_reply(scripted.get(index).unwrap_or(&definition["defaultReply"]))).collect()
        };
        let server = serve(replies).await;
        let mut harness = setup_database(buffered_oracle_database(first, result, &server.origin));
        if id == "empty-url" {
            // `fetch` refuses the relative URL before any network access, and the route fails as TypeScript's does.
            let ready = harness.ready().await;
            let ticket = ready.ticket().clone();
            let execution = finish(harness.execute(ready)).await;
            assert_eq!(phase(&execution), Phase::Failed);
            assert_eq!(harness.evidence(&ticket).failure, failure("network", None, Some("request")));
            let alert = &result["alerts"][0];
            assert_eq!(execution.diagnostic.as_ref().and_then(|diagnostic| diagnostic.prefix), alert["prefix"].as_str());
            assert!(server.requests().is_empty());
            assert_buffered_output(&harness, &execution, &result["stored"]["output"], id);
            continue;
        }
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = harness.execute(ready);
        if cancelled {
            server.seen().await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        let execution = finish(execution).await;
        let expected = &result["stored"]["output"];
        let expected_phase = if cancelled { Phase::Cancelled } else if expected.is_null() { Phase::Failed } else { Phase::Completed };
        assert_eq!(phase(&execution), expected_phase, "{id}: {execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), count, "{id}");
        for (request, attempt) in requests.iter().zip(result["requests"]["attempts"].as_array().unwrap()) {
            assert_eq!(Some(request.method.as_str()), attempt["method"].as_str(), "{id}");
            assert_eq!(Some(request.path.as_str()), attempt["path"].as_str(), "{id}");
        }
        assert!(requests.windows(2).all(|attempts| attempts[0].body == attempts[1].body), "{id}");
        assert_buffered_output(&harness, &execution, expected, id);
        let alerts = result["alerts"].as_array().unwrap();
        if let Some(alert) = alerts.first() {
            assert_eq!(alerts.len(), 1, "{id}");
            let diagnostic = execution.diagnostic.as_ref().expect("an error alert has a diagnostic");
            assert_eq!(diagnostic.prefix, alert["prefix"].as_str(), "{id}");
            let message = String::from_utf16_lossy(diagnostic.message.as_deref().expect("provider error text"));
            match alert["comparison"].as_str().unwrap() {
                "exact" => {
                    let expected = alert["rest"].as_str().unwrap()
                        .replace(super::openai_transport::tests::KEY, "[redacted]");
                    assert_eq!(message, expected, "{id}");
                }
                "engine-error-text" => {
                    let text: String = serde_json::from_str(&message).unwrap();
                    let status = definition["replies"][0]["status"].as_u64().unwrap_or(200);
                    let prefix = format!("HTTP {status} returned invalid JSON: ");
                    let sample = text.strip_prefix(&prefix).expect("bounded native JSON diagnostic");
                    assert!(sample.encode_utf16().count() <= 200, "{id}");
                }
                other => panic!("unexpected diagnostic comparison {other}"),
            }
        } else { assert!(execution.diagnostic.is_none(), "{id}"); }
    }
}

#[tokio::test]
async fn succ_buffered_literals_store_the_trimmed_row_under_its_exact_receipt() {
    let cases: Vec<_> = response_cases().into_iter().filter(|case| case.route == "success" && case.oracle_scope == "provider-envelope").collect();
    assert_eq!(cases.iter().map(|case| case.id.as_str()).collect::<Vec<_>>(),
        ["text-trim", "text-empty", "text-pair", "text-high-unit", "text-low-unit", "thinking-coerces-number", "text-cbs"]);
    for case in cases {
        let server = serve(vec![reply(case.content.get(), case.thinking.as_ref().map(|value| value.get()))]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        #[cfg(not(target_os = "windows"))]
        let execution = finish(harness.execute(ready)).await;
        #[cfg(target_os = "windows")]
        let execution = {
            use crate::ollama_ui_verification::{adapters, controller::{Controller, Gate, Kind, ResultKind}};
            let controller = Controller::default();
            let token = controller.arm(ticket.clone(), Gate::None).unwrap();
            let observation = controller.session(&token).unwrap();
            let actor = observation.enroll();
            let access = harness.access.clone();
            let execution = finish(tokio::spawn(async move {
                adapters::owner_scope(actor, owner::execute_ready_ollama(ready, access, OwnerLimits::production())).await
            })).await;
            let trace = observation.snapshot();
            assert!(trace.drained);
            assert_eq!(trace.invalid, None);
            assert_eq!(trace.events.iter().map(|event| event.kind).collect::<Vec<_>>(), [
                Kind::RequestFormatted, Kind::BufferDecoded, Kind::JsonParsed, Kind::ResponseTransformed,
                Kind::CreditEntered, Kind::CreditDelegated, Kind::CreditForwarded,
                Kind::OfferEntered, Kind::OfferDelegated, Kind::StoragePolicyApplied,
                Kind::OutputSegmentEntered, Kind::OutputAdmitted, Kind::OutputResolved,
                Kind::OfferForwarded, Kind::OwnerCompleted,
            ]);
            assert_eq!(trace.events.iter().find(|event| event.kind == Kind::OutputResolved).unwrap().result, Some(ResultKind::Committed));
            assert_eq!(trace.events.iter().find(|event| event.kind == Kind::OfferForwarded).unwrap().result, Some(ResultKind::Accepted));
            execution
        };
        assert_eq!(phase(&execution), Phase::Completed, "{}", case.id);
        // Policy T: isolated units are stored as U+FFFD, paired units keep their scalar.
        let expected = case.native_output.clone().unwrap_or_else(|| serde_json::from_str(case.output.as_ref().unwrap().get()).unwrap());
        assert_output_row(&harness, &ticket, &execution, &expected);
        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.cancel_decision, evidence.failure), (DispatchState::Issued, None, None), "{}", case.id);
        assert_eq!(server.requests().len(), 1);
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Completed);
    }
}

#[tokio::test]
async fn request_replacers_owner_matches_the_typescript_ollama_oracle() {
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};

    let oracle: Value = match std::env::var_os("RISUNEST_OLLAMA_PLUGIN_ORACLE") {
        Some(path) => serde_json::from_slice(&std::fs::read(path).unwrap()),
        None => serde_json::from_slice(include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-plugin.expected.json")),
    }.unwrap();
    let definitions = include_bytes!("../../../tests/fixtures/rust-core/provider/ollama-plugin.cases.json");
    assert_eq!(oracle["generator"], "benchmarks/generation-send/ollama-plugin-oracle.test.ts");
    assert_eq!(oracle["fixtureSha256"], hex::encode(Sha256::digest(definitions)));
    let cases: Value = serde_json::from_slice(definitions).unwrap();
    assert_eq!(oracle["schema"], cases["schema"]);
    let definitions = cases["cases"].as_array().unwrap();
    let recordings = oracle["cases"].as_array().unwrap();
    assert_eq!(recordings.len(), definitions.len());
    let baseline = &recordings[0]["result"]["database"];
    assert!(baseline.is_object());
    for (definition, recording) in definitions.iter().zip(recordings) {
        assert_eq!(definition["id"], recording["id"]);
        let id = definition["id"].as_str().unwrap();
        let expected = &recording["result"];
        let streaming = definition["streaming"] == true;
        let expected_requests = expected["requests"].as_array().unwrap();
        let server = serve(expected_requests.iter().map(|_| if streaming {
            Reply::Stream(vec![(stream_line(&json!({"message":{"content":"Synthetic plugin oracle reply."},"done":true})), None)])
        } else {
            reply(r#""Synthetic plugin oracle reply.""#, None)
        }).collect()).await;
        let mut database = expected.get("database").unwrap_or(baseline).clone();
        database["ollamaURL"] = json!(server.origin);
        if streaming { database["useStreaming"] = json!(true); }
        let request_state = definition.get("requestEffects").map(|_| database["characters"][0]["chats"][0]["scriptstate"].clone());
        let mut harness = setup_database(database);
        let before_sample = u32::try_from(definition["hooks"].as_array().unwrap().len()).unwrap();
        let after_sample = u32::try_from(definition["afterHooks"].as_array().map_or(0, Vec::len)).unwrap();
        let mut capture = output_host(false);
        capture.plugins = Some(PluginCapture { settled: true, replacer_before_request: before_sample, replacer_after_request: after_sample,
            chat_output: u32::from(before_sample != 0 || after_sample != 0), ..Default::default() });
        harness.intent.host = Some(capture);
        if streaming {
            assert!(expected["afterPrompt"].is_null(), "{id}: TypeScript called a hook for a stream");
        }
        let before = harness.messages();
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| {
            assert!(before_sample != 0 || (!streaming && after_sample != 0), "{id}: a send without an eligible hook opened an exchange port");
            Some(port.clone())
        });
        let owner = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        if before_sample != 0 {
            let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            let HostExchange::Call { id: call_id, .. } = call else { panic!("{id}: no callback"); };
            let wire = serde_json::to_value(&call).unwrap();
            assert_eq!(wire["call"]["kind"], "replacerBeforeRequest", "{id}");
            assert_eq!(wire["call"]["mode"], expected["mode"], "{id}");
            assert_eq!(wire["call"]["messages"], expected["prompt"], "{id}");
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::Issued, "{id}");
            assert!(server.requests().is_empty(), "{id}");
            let answer = serde_json::from_value(json!({ "id": call_id, "index": 0, "last": true,
                "text": serde_json::to_string(&expected["answer"]).unwrap() })).unwrap();
            let next = port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap();
            assert!(matches!(next, HostExchange::Idle), "{id}: {next:?}");
        }

        let invalid_after = after_sample != 0 && expected["afterAnswer"]["ok"] == true
            && expected["afterAnswer"].get("value").is_some_and(|value| !value.is_string());
        let after_attempts = if after_sample == 0 || streaming { &[][..] } else {
            expected["afterAttempts"].as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(expected))
        };
        if definition["banCharacterset"].is_array() {
            assert_eq!(after_attempts.len(), 2, "{id}: expected a rejected reply and a replacement");
        }
        for (index, attempt) in after_attempts.iter().enumerate() {
            let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            let HostExchange::Call { id: call_id, .. } = call else { panic!("{id}: no afterRequest call for attempt {}", index + 1); };
            assert_eq!(serde_json::to_value(&call).unwrap()["call"], json!({"kind":"replacerAfterRequest","mainRequest":true,
                "mode":attempt["afterMode"], "text":attempt["afterPrompt"]}), "{id}");
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::Issued, "{id}");
            assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts as usize, index + 1, "{id}");
            assert_eq!(server.requests().len(), index + 1, "{id}");
            assert_eq!(harness.messages(), before, "{id}: output was committed before the hook");
            let reply = if invalid_after {
                json!({"ok":false, "fallbackText":expected["reply"].as_str().expect("primitive fallback text")})
            } else { attempt["afterAnswer"].clone() };
            let answer = serde_json::from_value(json!({ "id": call_id, "index": 0, "last": true,
                "text": serde_json::to_string(&reply).unwrap() })).unwrap();
            let next = port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap();
            assert!(matches!(next, HostExchange::Idle), "{id}: {next:?}");
        }

        let execution = finish(owner).await;
        let requests = server.requests();
        let actual: Vec<_> = requests.iter().map(|request| std::str::from_utf8(&request.body).unwrap()).collect();
        let expected_bodies: Vec<_> = expected_requests.iter().map(|body| body.as_str().unwrap()).collect();
        assert_eq!(actual, expected_bodies, "{id}");
        if let Some(state) = request_state {
            assert_eq!(harness.conversation()["scriptstate"], state, "{id}: request variables leaked into the chat");
        }
        if let Some(result) = expected["reply"].as_str().filter(|_| !invalid_after) {
            assert_eq!(phase(&execution), Phase::Completed, "{id}");
            assert_output_row(&harness, &ticket, &execution, result);
        } else {
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            if invalid_after {
                let rows = harness.messages();
                assert_eq!(rows.len(), before.len() + 1, "{id}");
                assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
                assert_eq!(rows.last().unwrap()["data"], expected["reply"], "{id}");
                let receipt = execution.output.as_ref().expect("failed primitive result retained an output receipt");
                assert_eq!(receipt.output_hash, risunest_sync_wire::hash(expected["reply"].as_str().unwrap().as_bytes()), "{id}");
                assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt.clone()), "{id}");
            } else {
                assert_eq!(harness.messages(), before, "{id}");
                assert!(execution.output.is_none(), "{id}");
            }
            let detail = if matches!(id, "throw" | "after-throw") { "thrown" } else { "result" };
            let stage = if after_sample == 0 { "replacer-before" } else { "replacer-after" };
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            assert_eq!(Some(&diagnostic.failure), failure("plugin", Some(detail), Some(stage)).as_ref(), "{id}");
            if detail == "thrown" {
                assert_eq!(diagnostic.message.as_deref().map(String::from_utf16_lossy).as_deref(), expected["error"].as_str(), "{id}");
            } else {
                assert!(expected["error"].is_string() && diagnostic.message.is_none(), "{id}");
            }
        }
    }
}

async fn live_text(output: &super::live_output::LiveOutput) -> Arc<str> {
    wait_for_live_text(output, |_| true).await
}

async fn wait_for_live_text(output: &super::live_output::LiveOutput, matches: impl Fn(&str) -> bool) -> Arc<str> {
    let mut updates = output.subscribe();
    let current = tokio::time::timeout(std::time::Duration::from_secs(10),
        updates.wait_for(|state| state.text.as_deref().is_some_and(&matches)))
        .await.expect("stream did not publish the expected preview").unwrap().text.clone();
    current.unwrap()
}

fn stream_line(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    bytes
}

async fn wait_for_partial(store: &PersistentStore, ticket: &Ticket, sequence: u64) -> String {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some((stored_sequence, text)) = store.generation_stream_partial(ticket).unwrap() {
                if stored_sequence >= sequence {
                    assert_eq!(stored_sequence, sequence);
                    return text;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the stream did not checkpoint its published preview")
}

#[tokio::test]
async fn stream_read_command_delivers_deltas_resets_and_closure() {
    use super::commands;
    use crate::persistent_store::PersistentStoreState;
    use risunest_sync_wire::stamp::DecimalU64;
    use std::time::Duration;
    use tauri::Manager;

    let tail = Arc::new(Notify::new());
    let shifted = Arc::new(Notify::new());
    let rewrite = Arc::new(Notify::new());
    let more = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"A🙂"},"done":false})), None),
        (stream_line(&json!({"message":{"content":" tail"},"done":false})), Some(tail.clone())),
        (stream_line(&json!({"message":{"content":" shifted"},"done":false})), Some(shifted.clone())),
        (stream_line(&json!({"message":{"content":" rewrite"},"done":false})), Some(rewrite.clone())),
        (stream_line(&json!({"message":{"content":" more"},"done":false})), Some(more.clone())),
        (stream_line(&json!({"message":{"content":""},"done":true})), Some(Arc::new(Notify::new()))),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{
        "type":"character", "emotionImages":[["Happy","assets/happy.png"],["Sad","assets/sad.png"]], "customscript":[
        output_rule("^A", "@@emo Happy"), output_rule(" more$", "@@emo Sad"),
        output_rule(r"^A🙂 tail shifted$", "A🙃 shifted"), output_rule(r"^.* rewrite( more)?$", "Rewritten.")
    ]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::with_test_store(PersistentStore::open(harness.directory.path()).unwrap()));
    let subscribe = |have: Option<u64>, wait, seen| commands::stream(app.handle().clone(), ticket.clone(), have.map(DecimalU64), wait, seen);
    let read = |have, wait| subscribe(have, wait, None);
    let wire = |update| serde_json::to_value(update).unwrap();
    let expected = |sequence: &str, keep, append: &str, closed| json!({ "sequence": sequence, "keep": keep, "append": append, "closed": closed });
    assert!(!commands::status(app.handle().clone(), ticket.clone(), None).await.unwrap().streaming);
    assert_eq!(wire(read(None, Some(u64::MAX)).await.unwrap()), expected("0", 0, "", true));

    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*live_text(&live).await, "A🙂");
    assert!(commands::status(app.handle().clone(), ticket.clone(), None).await.unwrap().streaming);
    assert_eq!(wire(read(None, None).await.unwrap()), expected("1", 0, "A🙂", false));

    let request_wait = Some(u64::MAX);
    let old = tokio::spawn(subscribe(Some(1), request_wait, Some(1)));
    tokio::time::timeout(Duration::from_secs(5), live.wait_for_reader(2)).await.unwrap();
    assert!(!old.is_finished(), "matching cursor should wait for new text");
    let newest = tokio::spawn(read(Some(1), request_wait));
    let superseded = tokio::time::timeout(Duration::from_secs(5), old).await.expect("new read must release the old reader").unwrap().unwrap();
    assert_eq!(wire(superseded), expected("1", 3, "", false));
    tail.notify_one();
    assert_eq!(wire(tokio::time::timeout(Duration::from_secs(5), newest).await.unwrap().unwrap().unwrap()), expected("2", 3, " tail", false));

    assert_eq!(wire(read(Some(1), request_wait).await.unwrap()), expected("2", 0, "A🙂 tail", false));
    assert_eq!(wire(read(None, request_wait).await.unwrap()), expected("2", 0, "A🙂 tail", false));

    tokio::time::pause();
    let capped = tokio::spawn(read(Some(2), request_wait));
    live.wait_for_reader(6).await;
    tokio::time::advance(Duration::from_millis(24_999)).await;
    assert!(!capped.is_finished());
    let capped = tokio::time::timeout(Duration::from_millis(3), capped).await.expect("read wait must cap at 25 seconds").unwrap().unwrap();
    tokio::time::resume();
    assert_eq!(wire(capped), expected("2", 8, "", false));

    shifted.notify_one();
    assert_eq!(wire(read(Some(2), request_wait).await.unwrap()), expected("3", 1, "🙃 shifted", false));
    rewrite.notify_one();
    assert_eq!(wire(read(Some(3), request_wait).await.unwrap()), expected("4", 0, "Rewritten.", false));

    let waiting = tokio::spawn(subscribe(Some(4), request_wait, Some(4)));
    tokio::time::timeout(Duration::from_secs(5), live.wait_for_reader(9)).await.unwrap();
    more.notify_one();
    let update = tokio::time::timeout(Duration::from_secs(5), waiting).await.expect("same-text emotion must wake the reader").unwrap().unwrap();
    let history = json!({"count":6, "names":["Happy","Happy","Happy","Happy","Sad"]});
    let mut unchanged = expected("4", 10, "", false);
    unchanged["streamEmotions"] = history.clone();
    assert_eq!(wire(update), unchanged);

    let closing = tokio::spawn(subscribe(Some(4), request_wait, Some(6)));
    tokio::time::timeout(Duration::from_secs(5), live.wait_for_reader(10)).await.unwrap();
    let (settling, release) = hold_preparation(&harness, 0);
    let scope = owner::scope(&harness.store).unwrap();
    assert_eq!(owner::signal(&scope, &ticket, CancelReason::User), owner::Presence::Live);
    tokio::time::timeout(Duration::from_secs(5), settling).await.unwrap().unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), closing).await.expect("Stop must release the reader").unwrap().unwrap();
    assert_eq!(wire(closed), expected("4", 10, "", true));
    let awaiting_settlement = commands::status(app.handle().clone(), ticket.clone(), None).await.unwrap();
    assert_eq!((awaiting_settlement.phase, awaiting_settlement.streaming), (Phase::Running, true));
    assert_eq!(wire(read(None, None).await.unwrap()), expected("4", 0, "Rewritten.", true));
    let delivered = || commands::delivered_reply(&harness.store, &ticket, 4.into(), "character", "conversation", &awaiting_settlement.message_id);
    let final_frame = delivered().unwrap().expect("user Stop keeps the owned final frame");
    assert_eq!(final_frame.text.as_ref(), "Rewritten.");
    let presence = owner::signal(&scope, &ticket, CancelReason::Authority);
    let after_loss = delivered();
    release.send(()).unwrap();
    let execution = finish(task).await;
    assert_eq!(presence, owner::Presence::Live);
    assert!(after_loss.unwrap().is_none(), "authority loss invalidates the owned final frame");
    assert_eq!(execution.result.unwrap().phase, Phase::Cancelled);
    assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
    assert_eq!(serde_json::to_value(execution.stream_emotions).unwrap(), history);
    assert!(execution.emotions.is_empty());
    assert!(!commands::status(app.handle().clone(), ticket.clone(), None).await.unwrap().streaming);
    assert_eq!(wire(read(Some(4), request_wait).await.unwrap()), expected("0", 0, "", true));
    let unknown = Ticket { epoch: ticket.epoch, sequence: DecimalU64(ticket.sequence.0 + 1) };
    let error = commands::stream(app.handle().clone(), unknown, None, None, None).await.unwrap_err();
    assert!(matches!(error, StoreError::Validation { message } if message == "native-generation:unknown-ticket"));
}

#[test]
fn live_display_renders_the_delivered_row_without_saving_it() {
    use super::commands;
    use crate::render_display::tests::{check_live_render, prepare_delivery};
    use tauri::Manager;

    crate::render_display_regex::tests::on_stack(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let render = |continuing: bool| async move {
            let tail = Arc::new(Notify::new());
            // The editoutput pass reads the reply five times. Each time gives the next variable, so the CBS of the last one
            // is left for the first display pass.
            let suffix = "{{setvar::x::changed}}{{getvar::x}}|{{comment::shown}}|{{role}}|{{isfirstmsg}}|{{lastmessageid}}";
            let server = serve(vec![Reply::Stream(vec![
                (stream_line(&json!({"message":{"content":"Hello"},"done":false})), None),
                (stream_line(&json!({"message":{"content":" {{getvar::display}}"},"done":false})), Some(tail.clone())),
                (stream_line(&json!({"message":{"content":""},"done":true})), Some(Arc::new(Notify::new()))),
            ])]).await;
            let mut case = json!({
                "root":{"useStreaming":true,"streamingDeferDisplayProcessing":false},
                "conversation":{"scriptstate":{"$x":"original","$display":"{{getvar::second}}","$second":"{{getvar::third}}",
                    "$third":"{{getvar::fourth}}","$fourth":"{{getvar::fifth}}","$fifth":suffix}},
                "character":{"customscript":[{"type":"editdisplay","comment":"","ableFlag":false,
                    "in":"Translated","out":"Translated from {{lastmessage}} at {{chat_index}}"}]},
            });
            if continuing {
                case["messages"] = json!([
                    {"role":"char","chatId":"same","data":"Earlier","time":123},
                    {"role":"user","chatId":"middle","data":"Middle"},
                    {"role":"user","chatId":"same","data":"Start ","time":1768488840000_i64,"saying":"original"},
                ]);
            }
            let mut harness = output_harness(&server.origin, &case);
            if continuing { harness.intent.mode = super::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
            let ready = harness.ready().await;
            let ticket = ready.ticket().clone();
            let app = crate::test_app::mock_app();
            app.manage(PersistentStoreState::with_test_store(PersistentStore::open(harness.directory.path()).unwrap()));
            let read = |have| commands::stream(app.handle().clone(), ticket.clone(), have, None, None);
            let task = harness.execute(ready);
            server.seen().await;
            let scope = owner::scope(&harness.store).unwrap();
            let live = owner::stream_output(&scope, &ticket).unwrap();
            let initial = if continuing { "Start Hello" } else { "Hello" };
            assert_eq!(&*live_text(&live).await, initial);
            let first = serde_json::to_value(read(None).await.unwrap()).unwrap();
            let before = harness.conversation();
            let revision = harness.store.revision().unwrap();
            let mut context = json!({
                "characterId":"character", "conversationId":"conversation", "presetId":"preset-a",
                "chatId":harness.store.generation_status(&ticket).unwrap().message_id, "revision":revision,
                "index":3, "totalMessages":3, "prepared":[2,3], "live":{"ticket":ticket,"sequence":first["sequence"]},
            });
            if continuing {
                context["chatId"] = json!("same");
                context["index"] = json!(2);
                context["prepared"] = json!([0,2]);
                context["live"]["replaceTail"] = json!(true);
            }

            // The owner can advance while the page still displays the last delivered snapshot.
            tail.notify_one();
            assert_eq!(&*wait_for_live_text(&live, |text| text != initial).await, format!("{initial} {suffix}"));
            check_live_render(&mut harness.store, &context);
            let second = serde_json::to_value(read(Some(1.into())).await.unwrap()).unwrap();
            let old = context.clone();
            context["live"]["sequence"] = second["sequence"].clone();
            let prepared = prepare_delivery(&mut harness.store, &context);
            let expected = if continuing { r#"Start Hello original|<div class="risu-comment">shown</div>|user|0|2"# }
                else { r#"Hello original|<div class="risu-comment">shown</div>|char|0|3"# };
            assert_eq!(prepared["text"], expected, "first pass on delivered row: {prepared}");
            assert_eq!(prepared["reads"], json!(["x"]));

            let declined = json!({"declined":"display-live"});
            if continuing {
                let mut full = context.clone();
                full.as_object_mut().unwrap().remove("prepared");
                assert_eq!(prepare_delivery(&mut harness.store, &full), prepared, "complete history");
                let mut wrong = context.clone();
                wrong["index"] = json!(0);
                assert_eq!(prepare_delivery(&mut harness.store, &wrong), declined, "earlier duplicate id");
                wrong["index"] = json!(3);
                wrong["live"].as_object_mut().unwrap().remove("replaceTail");
                assert_eq!(prepare_delivery(&mut harness.store, &wrong), declined, "Continue as append");
            }
            assert_eq!(prepare_delivery(&mut harness.store, &old), declined, "superseded delivery");
            for field in ["characterId", "conversationId", "chatId"] {
                let mut wrong = context.clone();
                wrong[field] = json!("another");
                assert_eq!(prepare_delivery(&mut harness.store, &wrong), declined, "wrong {field}");
            }
            let mut missing = context.clone();
            missing["live"]["ticket"]["sequence"] = json!((ticket.sequence.0 + 1).to_string());
            assert_eq!(prepare_delivery(&mut harness.store, &missing), declined, "unknown ticket");
            assert_eq!(harness.conversation(), before, "no transient or variable writes");
            assert_eq!(harness.store.revision().unwrap(), revision);
            assert_eq!(owner::signal(&scope, &ticket, CancelReason::User), owner::Presence::Live);
            assert_eq!(finish(task).await.result.unwrap().phase, Phase::Cancelled);
            assert_eq!(prepare_delivery(&mut harness.store, &context), declined, "owner gone");
        };
        runtime.block_on(render(false));
        runtime.block_on(render(true));
    });
}

#[tokio::test]
async fn stream_read_command_discards_an_update_after_library_replacement() {
    use super::commands;
    use crate::persistent_store::PersistentStoreState;
    use std::time::Duration;
    use tauri::Manager;

    let tail = Arc::new(Notify::new());
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Initial."},"done":false})), None),
        (stream_line(&json!({"message":{"content":" Old library."},"done":false})), Some(tail.clone())),
        (stream_line(&json!({"message":{"content":""},"done":true})), Some(terminal.clone())),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({}));
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::with_test_store(PersistentStore::open(harness.directory.path()).unwrap()));
    let read = |have, wait| commands::stream(app.handle().clone(), ticket.clone(), have, wait, None);
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*live_text(&live).await, "Initial.");
    assert_eq!(serde_json::to_value(read(None, None).await.unwrap()).unwrap()["append"], "Initial.");
    let status = harness.store.generation_status(&ticket).unwrap();
    let delivered = commands::delivered_reply(&harness.store, &ticket, 1.into(), "character", "conversation", &status.message_id).unwrap();
    assert_eq!(delivered.unwrap().time, status.message_time, "delivered message timestamp");
    let pending = tokio::spawn(read(Some(1.into()), Some(25_000)));
    tokio::time::timeout(Duration::from_secs(5), live.wait_for_reader(2)).await.unwrap();

    let stage = harness.store.replace_begin().unwrap();
    harness.store.replace_put_root(&stage.staging_id, &json!({"syntheticReplacement":true})).unwrap();
    harness.store.replace_put_presets(&stage.staging_id, &[]).unwrap();
    harness.store.replace_commit(&stage.staging_id, Some(harness.store.revision().unwrap())).unwrap();
    assert!(commands::delivered_reply(&harness.store, &ticket, 1.into(), "character", "conversation", &status.message_id)
        .unwrap().is_none(), "old library delivery");
    tail.notify_one();
    assert_eq!(&*wait_for_live_text(&live, |text| text != "Initial.").await, "Initial. Old library.");
    let update = tokio::time::timeout(Duration::from_secs(5), pending).await.unwrap().unwrap().unwrap();
    let closed = json!({"sequence":"0","keep":0,"append":"","closed":true});
    assert_eq!(serde_json::to_value(update).unwrap(), closed);
    assert_eq!(serde_json::to_value(read(None, None).await.unwrap()).unwrap(), closed);
    terminal.notify_one();
    finish(task).await;
}

#[tokio::test]
async fn streamed_send_runs_card_lua_once_after_the_terminal_parser() {
    use super::host_port::HostPort;
    use crate::native_script::lua_thread::RequestListenerNotice;
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let scripts = |code: &str| json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
    let handler = scripts(r#"function onOutput(id)
        local index = getChatLength(id) - 1
        local reply = getChatData(id, index)
        setChatVar(id, "seen", getChatVar(id, "parsed") .. ":" .. reply)
        setChat(id, index - 1, "Edited question.")
        setChat(id, -1, "Edited " .. reply)
        error("Synthetic nonfatal onOutput")
    end"#);
    for (case, changed) in [
        ("stop", None),
        ("dialog-stop", None),
        ("checkpoint-failure", None),
        ("complete", None),
        ("host", Some("onOutput = async(function(id) setChatVar(id, 'seen', 'late') alertInput(id, 'late'):await() setChatVar(id, 'seen', 'never') end)")),
        ("init", Some("function onOutput(id) end error('Synthetic initialization error')")),
    ] {
        let terminal = Arc::new(Notify::new());
        let server = serve(vec![Reply::Stream(vec![
            (stream_line(&json!({"message":{"content":"First"},"done":false})), None),
            (stream_line(&json!({"message":{"content":"seed{setvar::parsed::yes}} reply."},"done":true})), Some(terminal.clone())),
        ])]).await;
        let dialog = case == "dialog-stop";
        let triggers = if dialog {
            scripts(r#"onOutput = async(function(id) alertInput(id, getChatData(id, -1)):await() end)"#)
        } else { handler.clone() };
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},
            "character":{"type":"character","emotionImages":[["Happy","assets/happy.png"]],
                "customscript":[output_rule("seed", "{"), output_rule("reply", "@@emo Happy")],"triggerscript":triggers}}));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let observed = notices.clone();
        harness.host = harness.host.clone().with_listener_notices(Arc::new(|_| {}), Arc::new(|_| {}),
            Arc::new(move |notice| observed.lock().unwrap().push(notice)));
        harness.intent.host.as_mut().unwrap().page_calls = dialog;
        let mut ready = harness.ready().await;
        let port = Arc::<HostPort>::default();
        if dialog { ready.attach_host_port(|| Some(port.clone())); }
        let ticket = ready.ticket().clone();
        let mut limits = OwnerLimits::production();
        if case == "checkpoint-failure" {
            // A periodic preview write must not consume the injected terminal-store failure.
            limits.stream_checkpoint_interval = std::time::Duration::from_secs(120);
        }
        let task = harness.execute_with(ready, limits);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        assert_eq!(&*live_text(&live).await, "First", "{case}");
        assert!(notices.lock().unwrap().is_empty(), "{case}");
        let before = harness.conversation();
        assert!(before["scriptstate"].get("$seen").is_none());
        if let Some(code) = changed {
            harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(), value: scripts(code),
            }]), ..Default::default() });
        }
        if case == "checkpoint-failure" {
            // Read the terminal context, then fail before the staged reply reaches the store.
            harness.faults(vec![None, Some(Fault::Unavailable)]);
        }
        if case == "stop" { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        else { terminal.notify_one(); }
        let emotion = Some(super::live_output::StreamEmotions { count: 1, names: vec!["Happy".into()] });
        let staged = if dialog {
            let consumer = uuid::Uuid::new_v4();
            let id = plugin_editoutput::open_choice_dialog(&port, consumer, "First reply.").await;
            assert_eq!(live.emotions(), emotion, "{case}");
            let evidence = harness.evidence(&ticket);
            assert_eq!((evidence.status.phase, evidence.dispatch), (Phase::Running, DispatchState::Issued));
            let OutputState::Committed(receipt) = evidence.output else { panic!("missing parsed reply during onOutput") };
            assert_eq!(receipt.source_sequence, 1);
            assert_eq!(receipt.output_hash, risunest_sync_wire::hash(b"First reply."));
            let chat = harness.conversation();
            assert_eq!(chat["message"][harness.message_count]["data"], "First reply.");
            assert_eq!(chat["message"][harness.message_count]["chatId"], evidence.status.message_id);
            assert_eq!(chat["scriptstate"]["$parsed"], "yes");
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            assert!(plugin_editoutput::answer(&port, consumer, id, r#"{"ok":true,"value":"done"}"#).await.is_none());
            Some((receipt, chat))
        } else { None };
        let execution = finish(task).await;
        let (expected, text, failure) = match case {
            "checkpoint-failure" => (Phase::Failed, "First", failure("consumer", Some("delivery-unknown"), Some("offer"))),
            "complete" => (Phase::Completed, "Edited First reply.", None),
            "stop" => (Phase::Cancelled, "First", None),
            "dialog-stop" => (Phase::Cancelled, "First reply.", None),
            // The page function arrived with the changed card and this send has no page, so the call raises in the handler,
            // which keeps what it set before.
            "host" => (Phase::Completed, "First reply.", None),
            "init" => (Phase::Failed, "First reply.", failure("sdk", Some("trigger-error"), Some("output"))),
            _ => unreachable!(),
        };
        assert_eq!(phase(&execution), expected, "{case}: {:?}", execution.diagnostic);
        if case == "init" {
            let shown = execution.diagnostic.as_ref().unwrap().message.as_deref().map(String::from_utf16_lossy).unwrap();
            assert!(shown.ends_with("Synthetic initialization error"), "{shown}");
        }
        assert_eq!(harness.evidence(&ticket).failure, failure, "{case}");
        match case {
            "complete" | "dialog-stop" => assert_eq!(execution.stream_emotions, emotion, "{case}"),
            "stop" | "checkpoint-failure" => assert!(execution.stream_emotions.is_none(), "{case}"),
            _ => {}
        }
        let finalized = matches!(case, "complete" | "init" | "host");
        assert_output_row_at(&harness, &ticket, &execution, text, if finalized { 2 } else { 1 });
        let after = harness.conversation();
        let mut history = before["message"].as_array().unwrap().clone();
        if case == "complete" {
            history.last_mut().unwrap()["data"] = json!("Edited question.");
            assert_eq!(after["scriptstate"]["$seen"], "yes:First reply.");
        } else if case == "host" {
            assert_eq!(after["scriptstate"]["$seen"], "late");
        } else {
            assert!(after["scriptstate"].get("$seen").is_none(), "{case}");
        }
        assert_eq!(&harness.messages()[..history.len()], &history, "{case}");
        assert_eq!(after["scriptstate"]["$parsed"], if finalized || dialog { json!("yes") } else { Value::Null }, "{case}");
        let revision = harness.store.revision().unwrap();
        if let Some((receipt, chat)) = staged {
            assert_eq!(revision, receipt.receipt_revision);
            assert_eq!(execution.output, Some(receipt));
            let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
            assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, Phase::Cancelled);
            assert_eq!(reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value, chat);
            assert_eq!(reopened.revision().unwrap(), revision);
        }
        assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status) if status.phase == expected), "{case}");
        assert_eq!(harness.store.revision().unwrap(), revision, "{case}");
        let expected_notices = match case {
            "complete" => vec![RequestListenerNotice::Error { message: "[string \"...\"]:7: Synthetic nonfatal onOutput".into(),
                script: Some("Synthetic character".into()) }],
            "host" => vec![RequestListenerNotice::Error { message: "alertInput is not available here".into(),
                script: Some("Synthetic character".into()) }],
            _ => Vec::new(),
        };
        assert_eq!(*notices.lock().unwrap(), expected_notices, "{case}");
        assert_eq!(server.requests().len(), 1, "{case}");
    }
}

#[tokio::test]
async fn buffered_continue_card_lua_edits_the_combined_reply_in_place() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for plugin in [false, true] { check_buffered_lua_continue(plugin).await; }
}

async fn check_buffered_lua_continue(plugin: bool) {
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-continue.json")).unwrap();
    let suffix = fixture["reply"].as_str().unwrap().trim_end().to_owned();
    let server = serve(vec![reply(&json!(suffix).to_string(), None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"messages":fixture["messages"],"conversation":{"scriptstate":{"$mood":"old"}},
        "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[
            {"type":"triggerlua","code":r#"
            listenEdit("editOutput", function(id, value, meta)
                local index = getChatLength(id) - 1
                if meta.index == index + 1 then
                    setChatVar(id, "suffix", value)
                    setDescription(id, "First pass.")
                    setChat(id, index - 1, "Edited")
                    setChat(id, index, "Temporary tail.")
                    return "Discarded first pass."
                end
                setChatVar(id, "second", getChatVar(id, "suffix") .. "|" .. getChatData(id, meta.index))
                setChatVar(id, "description", getDescription(id) .. "|" .. cbs("{{description}}"))
                setChat(id, index - 1, getChatData(id, index - 1) .. " before")
                return value .. " Combined."
            end)
            function onOutput(id)
                local index = getChatLength(id) - 1
                setChat(id, index - 1, getChatData(id, index - 1) .. " continuation.")
                setChat(id, index, getChatData(id, index) .. " Edited.")
            end"#}
        ]}]}}));
    if plugin { harness = plugin_editoutput::sampled(harness, 1, 0); }
    harness.intent.mode = super::inputs::SendMode::Continue { used_continue_tokens: 0 };
    let mut before = harness.messages();
    let original = before.pop().unwrap();
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = if plugin {
        plugin_editoutput::replay_lua_continue(&harness, ready, &original, &suffix).await
    } else { finish(harness.execute(ready)).await };
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let status = harness.store.generation_status(&ticket).unwrap();
    assert_eq!(status.continued_message_id.as_deref(), original["chatId"].as_str());
    let rows = harness.messages();
    let (tail, earlier) = rows.split_last().unwrap();
    before.last_mut().unwrap()["data"] = json!("Edited before continuation.");
    assert_eq!(earlier, before);
    assert_eq!(tail["data"], format!("{} Combined. Edited.", fixture["output"].as_str().unwrap()));
    let state = &harness.conversation()["scriptstate"];
    assert_eq!(state["$second"], format!("{}|Temporary tail.", suffix.trim()));
    assert_eq!(state["$description"], "First pass.|First pass.");
    assert_eq!(state["$mood"], "old");
    assert_eq!(tail["chatId"], status.message_id);
    assert_eq!(tail["futureMessage"], original["futureMessage"]);
    let receipt = execution.output.unwrap();
    assert_eq!(receipt.source_sequence, 2);
    assert_eq!(receipt.output_hash, risunest_sync_wire::hash(tail["data"].as_str().unwrap().as_bytes()));
    assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_keeps_one_dispatch_and_skips_buffered_after_request() {
    use std::time::Duration;
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"cat"},"done":false})), None),
        (stream_line(&json!({"message":{"content":"alog END."},"done":true})), Some(terminal.clone())),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true,"banCharacterset":["Latin"]},
        "character":{"customscript":[output_rule(r"^cat\b", "dog"), output_rule(r" END\.$", " closed.")]}}));
    harness.intent.host.as_mut().unwrap().plugins = Some(PluginCapture { settled: true, replacer_before_request: 1,
        replacer_after_request: 1, ..Default::default() });
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).expect("streaming must ignore a banned Latin script");
    let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("stream missed beforeRequest"); };
    assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "replacerBeforeRequest");
    assert!(server.requests().is_empty());
    let reply = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
    assert!(matches!(port.exchange(consumer, true, Some(id), Some(reply), Duration::ZERO).await.unwrap(), HostExchange::Idle));
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    let revision = harness.store.revision().unwrap();
    let before = harness.messages();
    assert_eq!(&*live_text(&live).await, "dog");
    assert_eq!(harness.store.revision().unwrap(), revision);
    assert_eq!(harness.messages(), before);
    assert_eq!(harness.store.generation_status(&ticket).unwrap().checkpoint.0, 0);
    terminal.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert_output_row(&harness, &ticket, &execution, "catalog closed.");
    assert!(matches!(port.exchange(consumer, true, None, None, Duration::ZERO).await.unwrap(), HostExchange::Idle));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, ORACLE_REQUEST.replace(r#""stream":false"#, r#""stream":true"#).as_bytes());
}

#[tokio::test]
async fn streamed_send_checkpoints_its_latest_processed_preview_while_the_provider_is_held() {
    use std::time::Duration;
    let tail = Arc::new(Notify::new());
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Raw opening."},"done":false})), None),
        (stream_line(&json!({"message":{"content":" More."},"done":false})), Some(tail.clone())),
        (stream_line(&json!({"message":{"content":" Done."},"done":true})), Some(terminal.clone())),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},
        "character":{"customscript":[output_rule("^Raw", "{{screenwidth}}x{{screenheight}} {{metadata::language}} {{triggerid}}")]}}));
    harness.intent.host.as_mut().unwrap().cbs = Some(crate::cbs_records::CbsHost {
        screen_width: 390, screen_height: 844, app_version: "2.1.3".into(), language: "ko".into(), browser_language: "en-US".into(),
        trigger_id: Some("reply-click".into()), locale_formats: None,
    });
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let mut limits = OwnerLimits::production();
    limits.stream_checkpoint_interval = Duration::from_secs(3);
    let task = harness.execute_with(ready, limits);
    server.seen().await;
    let (revision, messages) = (harness.store.revision().unwrap(), harness.messages());
    assert_eq!(wait_for_partial(&harness.store, &ticket, 1).await, "390x844 ko reply-click opening.");
    tail.notify_one();
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*wait_for_live_text(&live, |text| text.ends_with("More.")).await, "390x844 ko reply-click opening. More.");
    assert_eq!(harness.store.generation_stream_partial(&ticket).unwrap(), Some((1, "390x844 ko reply-click opening.".into())));
    assert_eq!(wait_for_partial(&harness.store, &ticket, 2).await, "390x844 ko reply-click opening. More.");
    let status = harness.store.generation_status(&ticket).unwrap();
    assert_eq!((status.phase, status.checkpoint.0), (Phase::Running, 0));
    assert_eq!((harness.store.revision().unwrap(), harness.messages()), (revision, messages));

    terminal.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "390x844 ko reply-click opening. More. Done.");
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert!(harness.store.generation_stream_partial(&ticket).unwrap().is_none());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editoutput_dynamic_assets_share_search_across_stream_and_terminal() {
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"See {{img::dusk}}"},"done":false})), None),
        (stream_line(&json!({"message":{"content":" and {{image::dusk}}."},"done":true})), Some(terminal.clone())),
    ])]).await;
    let embeddings = serve((0..2).map(|_| Reply::Respond {
        status: "200 OK", body: br#"{"data":[{"embedding":[1,0]}]}"#.to_vec(),
    }).collect()).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"useStreaming":true,"dynamicAssets":true,"hypaModel":"custom",
            "hypaCustomSettings":{"url":embeddings.origin,"model":"synthetic-embedding","key":""}},
        "character":{"additionalAssets":[["Night","assets/night.png","png"]],"customscript":[output_rule("dusk", "evening")]}
    }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    live.read(Some(0), std::time::Duration::from_secs(20), None).await;
    assert_eq!(live.newest().as_deref(), Some("See {{img::Night}}"));
    terminal.notify_one();
    let execution = finish(task).await;
    let requests = embeddings.requests();
    let bodies: Vec<Value> = requests.iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect();
    assert_eq!(bodies, [json!({"model":"synthetic-embedding","input":["Night"]}),
        json!({"model":"synthetic-embedding","input":"evening"})]);
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(server.requests().len(), 1);
    assert_output_row(&harness, &ticket, &execution, "See {{img::Night}} and {{image::Night}}.");
}

// The TS stream oracle's `remove-incomplete` row: each published snapshot is trimmed before the scripts run, so `Sec`
// never gains the rule's period, and the stored reply is trimmed the same way.
#[tokio::test]
async fn streamed_send_trims_each_published_snapshot_before_its_scripts() {
    let gates: Vec<Arc<Notify>> = (0..4).map(|_| Arc::default()).collect();
    let frames = [("No stop yet", false), (". Sec", false), ("ond", false), (" part! Tail", true)];
    let server = serve(vec![Reply::Stream(frames.iter().zip(&gates).map(|((content, done), gate)|
        (stream_line(&json!({"message":{"content":content},"done":done})), Some(gate.clone()))).collect())]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true,"removeIncompleteResponse":true},
        "character":{"customscript":[output_rule("Sec$", "Sec.")]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    for (gate, expected) in gates.iter().zip(["", "No stop yet.", "No stop yet."]) {
        gate.notify_one();
        assert_eq!(&*wait_for_live_text(&live, |text| text == expected).await, expected);
    }
    gates[3].notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "No stop yet. Second part!");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, ORACLE_REQUEST.replace(r#""stream":false"#, r#""stream":true"#).as_bytes());
}

#[tokio::test]
async fn streamed_send_distinguishes_an_empty_preview_from_no_preview_when_stopped() {
    let first = Arc::new(Notify::new());
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":""},"done":false})), Some(first.clone())),
        (stream_line(&json!({"message":{"content":"Never sent."},"done":true})), Some(terminal)),
    ])]).await;
    let mut harness = setup(&server.origin, json!({"useStreaming":true}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let mut limits = OwnerLimits::production();
    limits.stream_checkpoint_interval = std::time::Duration::from_millis(10);
    let task = harness.execute_with(ready, limits);
    server.seen().await;
    let scope = owner::scope(&harness.store).unwrap();
    let live = owner::stream_output(&scope, &ticket).unwrap();
    assert!(live.newest().is_none());
    assert!(harness.store.generation_stream_partial(&ticket).unwrap().is_none());
    // The response context opens normally. The first private write cannot open the store.
    harness.faults(vec![None, Some(Fault::Unavailable)]);
    first.notify_one();
    assert_eq!(&*live_text(&live).await, "");
    let revision = harness.store.revision().unwrap();
    assert_eq!(wait_for_partial(&harness.store, &ticket, 1).await, "");
    assert_eq!(harness.store.revision().unwrap(), revision);
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    assert_output_row(&harness, &ticket, &execution, "");
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert!(harness.store.generation_stream_partial(&ticket).unwrap().is_none());
    assert!(owner::stream_output(&scope, &ticket).is_none());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_stop_pins_its_decision_while_dispatch_acknowledgement_is_held() {
    use crate::persistent_store::generation::TerminalDecision;

    let server = serve(Vec::new()).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let (entered, reached) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    harness.faults(vec![None, Some(Fault::Retained { after: true, fail: false, entered, release: wait })]);
    let task = harness.execute(ready);
    tokio::time::timeout(std::time::Duration::from_secs(10), reached).await.unwrap().unwrap();
    let revision = harness.store.revision().unwrap();
    let issued = harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_id.unwrap();
    let status = service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let stopped = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!((status.checkpoint.0, stopped.dispatch_id.as_deref(), stopped.dispatch_attempts), (0, Some(issued.as_str()), 1));
    assert_eq!((stopped.cancel, stopped.terminal),
        (Some(CancelReason::User), Some(TerminalDecision::Cancelled { reason: CancelReason::User })));
    assert!(server.requests().is_empty());
    release.send(()).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    assert_eq!(execution.dispatch_id.as_deref(), Some(issued.as_str()));
    assert!(execution.output.is_none());
    assert_eq!(harness.store.revision().unwrap(), revision);
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn streamed_send_closes_on_edit_plugin_and_lifecycle_with_the_published_text() {
    for reason in [CancelReason::Edit, CancelReason::Plugin, CancelReason::Lifecycle] {
        let pending = Arc::new(Notify::new());
        let preview = "Kept.{{addvar::counter::1}}";
        let server = serve(vec![Reply::Stream(vec![
            (stream_line(&json!({"message":{"content":preview},"done":false})), None),
            (stream_line(&json!({"message":{"content":" Never shown."},"done":true})), Some(pending)),
        ])]).await;
        let mut harness = output_harness(&server.origin, &json!({"conversation":{"scriptstate":{"$counter":"0"}}}));
        let mut ready = harness.ready().await;
        ready.set_streaming();
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let scope = owner::scope(&harness.store).unwrap();
        let live = owner::stream_output(&scope, &ticket).unwrap();
        let revision = harness.store.revision().unwrap();
        let prior = harness.messages();
        assert_eq!(&*live_text(&live).await, preview);
        assert_eq!((harness.store.revision().unwrap(), harness.messages()), (revision, prior));
        if reason == CancelReason::Lifecycle {
            assert_eq!(owner::signal_live(&scope, &ticket, reason), owner::Presence::Live);
        } else {
            assert_eq!(service::cancel_generation_for(&mut harness.store, &ticket, reason).unwrap().checkpoint.0, 1);
        }
        assert!(!live.publish("Too late.".into()));
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{reason:?}");
        assert_output_row(&harness, &ticket, &execution, preview);
        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.cancel_decision), (DispatchState::Issued, Some(reason)));
        assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 1);
        assert_eq!(harness.conversation()["scriptstate"]["$counter"], "0");
        assert_eq!(harness.store.revision().unwrap(), revision + 1);
        assert_eq!(server.requests().len(), 1);
        assert!(owner::stream_output(&scope, &ticket).is_none());
    }
}

#[tokio::test]
async fn streamed_send_recovers_a_live_only_stop_when_the_driver_is_dropped() {
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Published before stop."},"done":false})), None),
        (stream_line(&json!({"done":true})), Some(Arc::default())),
    ])]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let scope = owner::scope(&harness.store).unwrap();
    let live = owner::stream_output(&scope, &ticket).unwrap();
    let (liveness, _) = owner::preparation_control(&scope, &ticket).unwrap();
    let revision = harness.store.revision().unwrap();
    assert_eq!(&*live_text(&live).await, "Published before stop.");
    live.read(None, std::time::Duration::ZERO, None).await;
    let message_id = harness.store.generation_status(&ticket).unwrap().message_id;
    let delivered = || super::commands::delivered_reply(&harness.store, &ticket, 1.into(), "character", "conversation", &message_id).unwrap();
    assert_eq!(delivered().unwrap().text.as_ref(), "Published before stop.");
    assert_eq!(owner::signal_live(&scope, &ticket, CancelReason::Lifecycle), owner::Presence::Live);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while liveness.strong_count() != 0 { tokio::task::yield_now().await; }
    }).await.expect("stopped worker must release its liveness witness");
    assert!(delivered().is_none(), "abandoned delivery before recovery");
    let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
    assert_eq!((status.phase, status.checkpoint.0, status.committed_revision), (Phase::Cancelled, 1, Some(revision + 1)));
    assert_eq!(harness.messages().last().unwrap()["data"], "Published before stop.");
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.cancel_decision, evidence.dispatch), (Some(CancelReason::Lifecycle), DispatchState::Issued));
    assert!(matches!(evidence.output, OutputState::Committed(receipt) if receipt.source_sequence == 1));
    assert!(!owner::registered(&scope, &ticket));
    server.stream_closed().await;
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_stop_uses_the_frozen_preview_after_a_deferred_failure() {
    let abort = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Published before failure."},"done":false})), None),
        (stream_line(&json!({"error":"Synthetic failure"})), Some(abort.clone())),
    ])]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    // The first response context succeeds, then the segment that would close and settle cannot enter the store.
    harness.output_faults(vec![None, Some(Fault::Unavailable)]);
    let task = harness.execute(ready);
    server.seen().await;
    let scope = owner::scope(&harness.store).unwrap();
    let live = owner::stream_output(&scope, &ticket).unwrap();
    let revision = harness.store.revision().unwrap();
    assert_eq!(&*live_text(&live).await, "Published before failure.");
    abort.notify_one();
    let execution = finish(task).await;
    assert!(execution.result.is_err());
    assert!(owner::stream_output(&scope, &ticket).is_none());
    assert_eq!(harness.store.revision().unwrap(), revision);
    let status = service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Plugin).unwrap();
    assert_eq!((status.phase, status.checkpoint.0, status.committed_revision), (Phase::Cancelled, 1, Some(revision + 1)));
    assert_eq!(harness.messages().last().unwrap()["data"], "Published before failure.");
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.cancel_decision, evidence.dispatch), (Some(CancelReason::Plugin), DispatchState::Issued));
    assert!(matches!(evidence.output, OutputState::Committed(receipt) if receipt.source_sequence == 1));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_stopped_while_its_terminal_offer_is_unresolved_keeps_the_committed_reply() {
    let terminal = Arc::new(Notify::new());
    let text = "Committed before the stop.";
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":text},"done":false})), None),
        (stream_line(&json!({"done":true})), Some(terminal.clone())),
    ])]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let (entered, reached) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    // The terminal write commits and loses its acknowledgement, and its first resolution cannot enter the store.
    harness.output_faults(vec![None, None, Some(Fault::Retained { after: true, fail: true, entered, release: wait }), Some(Fault::Unavailable)]);
    let task = harness.execute(ready);
    server.seen().await;
    let scope = owner::scope(&harness.store).unwrap();
    let live = owner::stream_output(&scope, &ticket).unwrap();
    let revision = harness.store.revision().unwrap();
    assert_eq!(&*live_text(&live).await, text);
    terminal.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), reached).await.unwrap().unwrap();
    assert_eq!(owner::signal_live(&scope, &ticket, CancelReason::Lifecycle), owner::Presence::Live);
    release.send(()).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, text);
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_deferred_terminal_does_not_claim_a_matching_closing_receipt() {
    let terminal = Arc::new(Notify::new());
    let text = "Same visible text.";
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":text},"done":false})), None),
        (stream_line(&json!({"done":true})), Some(terminal.clone())),
    ])]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    // Both response contexts succeed, then the terminal write and its first resolution fail to enter.
    harness.output_faults(vec![None, None, Some(Fault::Unavailable), Some(Fault::Unavailable)]);
    let task = harness.execute(ready);
    server.seen().await;
    let scope = owner::scope(&harness.store).unwrap();
    let live = owner::stream_output(&scope, &ticket).unwrap();
    let revision = harness.store.revision().unwrap();
    assert_eq!(&*live_text(&live).await, text);
    terminal.notify_one();
    let execution = finish(task).await;
    assert!(execution.result.is_err());
    assert_eq!(harness.store.revision().unwrap(), revision);
    let (presence, closing) = owner::signal_with_output(&scope, &ticket, CancelReason::User);
    assert_eq!(presence, owner::Presence::Abandoned);
    let (capability, stream) = closing.unwrap();
    let closing = stream.output.unwrap();
    assert_eq!(closing.text.as_ref(), text);
    let checkpoint = super::operation::Checkpoint { sequence: 1, text: closing.text.to_string() };
    // Reproduce a closing write whose separate cancel-decision write did not reach the journal.
    let partial = harness.store.generation_checkpoint_with(&capability, &checkpoint, Some(&closing.info)).unwrap();
    assert_eq!(partial.phase, Phase::Running);
    assert_eq!(harness.evidence(&ticket).cancel_decision, None);
    let settled = service::resolve_owner(&mut harness.store, &ticket).unwrap();
    assert_eq!((settled.phase, settled.checkpoint.0, settled.committed_revision), (Phase::Cancelled, 1, Some(revision + 1)));
    assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
    assert_eq!(harness.messages().last().unwrap()["data"], text);
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_closing_keeps_an_edit_and_its_own_text() {
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Kept beside the edit."},"done":false})), None),
        (stream_line(&json!({"done":true})), Some(Arc::default())),
    ])]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*live_text(&live).await, "Kept beside the edit.");
    edit_first_message(&mut harness.store, "Edited while streaming.");
    let (revision, rows) = (harness.store.revision().unwrap(), harness.messages());
    service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Edit).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.status.checkpoint.0, evidence.dispatch, evidence.cancel_decision),
        (1, DispatchState::Issued, Some(CancelReason::Edit)));
    let stored = harness.messages();
    assert_eq!((harness.store.revision().unwrap(), &stored[..rows.len()]), (revision + 1, &rows[..]));
    assert_eq!((stored.len(), &stored[rows.len()]["data"]), (rows.len() + 1, &json!("Kept beside the edit.")));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streamed_send_failure_closes_the_newest_successfully_processed_text() {
    for (read_cut, terminal) in [(true, false), (false, false), (false, true)] {
        let failed_output = !read_cut;
        let next = Arc::new(Notify::new());
        let first = stream_line(&json!({"message":{"content":"Kept."},"done":false}));
        let second = stream_line(&json!({"message":{"content":" then."},"done":terminal}));
        let steps = vec![(first, None), (second, Some(next.clone()))];
        let server = serve(vec![if read_cut { Reply::InterruptedStream(steps) } else { Reply::Stream(steps) }]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[
            output_rule(r"then\.$", if failed_output { "A long replacement that exceeds the processed text bound." } else { "processed." }),
        ]}}));
        let mut ready = harness.ready().await;
        ready.set_streaming();
        let ticket = ready.ticket().clone();
        let mut limits = OwnerLimits::production();
        limits.transport.max_output_bytes = 32;
        let task = harness.execute_with(ready, limits);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let revision = harness.store.revision().unwrap();
        assert_eq!(&*live_text(&live).await, "Kept.");
        assert_eq!(harness.store.revision().unwrap(), revision);
        next.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Failed);
        let (text, expected) = if failed_output { ("Kept.", failure("limit", Some("output-bytes"), Some("output"))) }
            else { ("Kept. processed.", failure("decode", Some("reader"), Some("body"))) };
        assert_eq!(harness.evidence(&ticket).failure, expected);
        assert_output_row(&harness, &ticket, &execution, text);
        assert_eq!(harness.store.revision().unwrap(), revision + 1);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn streamed_send_trigger_failure_keeps_the_parsed_reply_and_variable_prefix() {
    let cases = raw_output_trigger_cases();
    for (id, explicit, deferred) in [
        ("output-trigger-failure-prefix", false, false),
        ("output-trigger-windowed-failure-prefix", true, false),
        ("output-trigger-windowed-failure-prefix", false, true),
    ] {
        let raw = cases.iter().find(|raw| serde_json::from_str::<ResponseCase>(raw.get()).unwrap().id == id).unwrap();
        let mut case: Value = serde_json::from_str(raw.get()).unwrap();
        if deferred {
            // Keep the failing output trigger's variable write, but leave message access to a read-only start handler.
            case["root"]["localStopStrings"] = json!([]);
            case["messages"][0]["data"] = json!("A".repeat(2048));
            let triggers = case["character"]["triggerscript"].as_array_mut().unwrap();
            triggers[0]["effect"].as_array_mut().unwrap().retain(|effect| effect["type"] != "v2ModifyChat");
            triggers.push(json!({"type":"start","conditions":[],"effect":[{"type":"triggerlua",
                "code":"function onStart(id) setChatVar(id, 'prefix', getChatData(id, 0):sub(1, 1)) end"}]}));
        }
        case["root"]["useStreaming"] = json!(true);
        case["character"]["emotionImages"] = json!([["Happy","assets/happy.png"]]);
        case["character"]["customscript"] = json!([output_rule("seed", "{"), output_rule(" from ", "@@emo Happy")]);
        let (preview, rest) = case["content"].as_str().unwrap().split_once(' ').unwrap();
        // The final edit creates a current-chat write before the trigger fails without yielding to a host.
        let tail = ["seed{setvar::parsed::yes}} ", rest].concat();
        let terminal = Arc::new(Notify::new());
        let server = serve(vec![Reply::Stream(vec![
            (stream_line(&json!({"message":{"content":preview},"done":false})), None),
            (stream_line(&json!({"message":{"content":tail},"done":true})), Some(terminal.clone())),
        ])]).await;
        let mut harness = output_harness(&server.origin, &case);
        harness.intent.history_window = explicit.then_some(super::inputs::HistoryWindowRequest { multiplier: 1.0 });
        let ready = if deferred {
            let (ticket, ..) = harness.store.generation_reserve_ollama_limited(&harness.intent, None, 1024).unwrap();
            harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await
        } else { harness.ready().await };
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        assert_eq!(harness.store.active_revision_readers(), 0, "{id}");
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        assert_eq!(&*live_text(&live).await, preview, "{id}");
        let before = harness.conversation();
        if deferred { assert_eq!(before["scriptstate"]["$prefix"], "A"); }
        terminal.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Failed, "{id}: {:?}", execution.diagnostic);
        assert_eq!(harness.evidence(&ticket).failure, failure("invalid", Some("trigger-extract-null"), Some("output")), "{id}");
        assert_output_row(&harness, &ticket, &execution, case["output"].as_str().unwrap());
        assert_eq!(execution.stream_emotions, Some(super::live_output::StreamEmotions { count: 1, names: vec!["Happy".into()] }), "{id}");
        let mut expected = before["scriptstate"].clone();
        expected["$parsed"] = json!("yes");
        if !explicit { expected["$triggerSaw"] = case["output"].clone(); }
        assert_eq!(harness.conversation()["scriptstate"], expected, "{id}");
        assert_eq!(&harness.messages()[..harness.message_count], before["message"].as_array().unwrap(), "{id}");
        let revision = harness.store.revision().unwrap();
        assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status) if status.phase == Phase::Failed), "{id}");
        assert_eq!(harness.store.revision().unwrap(), revision, "{id}");
        assert_eq!(server.requests().len(), 1, "{id}");
    }
}

#[tokio::test]
async fn streamed_send_skips_a_limited_output_rule_through_final_storage() {
    use std::sync::atomic::Ordering;

    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Seed"},"done":false})), None),
        (stream_line(&json!({"message":{"content":"."},"done":true})), Some(terminal.clone())),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"useStreaming":true},
        "conversation":{"scriptstate":{"$nested":format!("{}b{}", "(?:".repeat(300), ")".repeat(300))}},
        "character":{"customscript":[
            {"type":"editoutput","in":"{{getvar::nested}}","out":"replaced","ableFlag":true,"flag":"gi<cbs>"},
            output_rule("Seed", "Grown")
        ]}
    }));
    let notices = Arc::new(AtomicUsize::new(0));
    let seen = notices.clone();
    harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*live_text(&live).await, "Grown");
    // The final pass reads fresh variables. The same limited rule now matches, but remains skipped for this send.
    commit_output_context_edit(&mut harness, json!({"$nested":"seed"}), None);
    terminal.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "Grown.");
    assert_eq!(notices.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn streamed_send_final_uses_the_latest_fenced_variables_and_the_absolute_preview_index() {
    let terminal = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"{{getvar::mood}} {{chatindex}}"},"done":false})), None),
        (stream_line(&json!({"message":{"content":" / {{lastmessage}}"},"done":true})), Some(terminal.clone())),
    ])]).await;
    let window: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-owner-window-response.json")).unwrap();
    let mut messages = window["messages"].clone();
    messages[0]["data"] = json!("Hidden.");
    messages[2]["data"] = json!("Visible.");
    let mut harness = output_harness(&server.origin, &json!({"messages":messages,"conversation":{"scriptstate":{"$mood":"before"}}}));
    harness.intent.history_window = Some(super::inputs::HistoryWindowRequest { multiplier: 1.0 });
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(&*live_text(&live).await, "before 4");
    commit_output_context_edit(&mut harness, json!({"$mood":"later"}), None);
    let revision = harness.store.revision().unwrap();
    terminal.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "later 4 / before 4");
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert_eq!(harness.conversation()["scriptstate"]["$mood"], "later");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let prompt: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(prompt["messages"].as_array().unwrap().iter().all(|message| message["content"] != "Hidden."));
}

#[test]
fn a_deferred_schema_releases_the_preparation_reader_only_when_it_needs_its_own_view() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for (schema, extract, deferred) in [
        ("interface Reply {\n{{getvar::key}}: string\n}", "answer", true),
        ("interface Reply {\nanswer: string\n}", "{{getvar::key}}", true),
        (r#"{"type":"string","description":"{{getvar::key}}"}"#, "answer", false),
        ("interface Reply {\nanswer: string\n}", "answer", false),
    ] {
        let mut harness = output_harness("http://127.0.0.1:9", &json!({
            "messages":[{"role":"char","data":"A".repeat(10_000),"chatId":"first"}, {"role":"user","data":"Last.","chatId":"last"}],
            "root":{"openAIKey":"synthetic-openai-key","localStopStrings":[]},
            "preset":{"aiModel":"gpt4o","maxContext":512,"jsonSchemaEnabled":true,"jsonSchema":schema,"extractJson":extract},
            "conversation":{"scriptstate":{"$key":"answer"}},
            "character":{"triggerscript":[{"comment":"read","type":"start","conditions":[],"effect":[
                {"type":"triggerlua","code":"function onStart(id) getChatData(id, 0) end"}]}]},
        }));
        harness.page_history();
        let store = &mut harness.store;
        let (ticket, ..) = store.generation_reserve_ollama_limited(&harness.intent, None, 1024).unwrap();
        let crate::native_generation::operation::Start::Started { owner, .. } = store.generation_start_preparation(&ticket).unwrap()
            else { panic!("not started") };
        store.generation_ensure_history_ids(&owner).unwrap();
        let pinned = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        assert_eq!(store.active_revision_readers(), 1);
        let mut turn = super::prepare::prepare_ollama(&pinned).unwrap();
        // Only a delayed renderer needs the captured view to outlive the snapshot. Literal settings need no copy.
        assert_eq!(store.active_revision_readers(), usize::from(!deferred), "{schema}, {extract}");
        drop(pinned);
        assert_eq!(store.active_revision_readers(), 0);
        let budget = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let (schema, key) = turn.schema.as_mut().unwrap().resolve(true, false, &budget).unwrap();
        assert!(schema.is_some());
        assert_eq!(key.unwrap().as_unicode(), Some("answer"));
    }
}

#[test]
fn a_send_releases_its_history_before_it_waits_for_the_reply() {
    use super::{ollama_decode::Cancellation, owner_response::{Previewed, Response}};
    use risunest_ir::{Text, Value as Ir};
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for (scripts, shown) in [(json!([]), "Reply."),
        (json!([{"type":"editoutput","in":"Reply","out":"{{previous_chat_log::0}} Reply"}]), "First. Reply.")] {
        let mut harness = output_harness("http://127.0.0.1:9", &json!({
            "messages":[{"role":"char","data":"First.","chatId":"first"}, {"role":"user","data":"Last.","chatId":"last"}],
            "character":{"customscript":scripts,"triggerscript":[{"comment":"read","type":"start","conditions":[],"effect":[
                {"type":"triggerlua","code":"function onStart(id) getChatData(id, 0) end"}]}]},
        }));
        harness.page_history();
        let store = &mut harness.store;
        let ticket = crate::native_generation::service::reserve_ollama(store, &harness.intent).unwrap();
        let crate::native_generation::operation::Start::Started { owner, .. } = store.generation_start_preparation(&ticket).unwrap()
            else { panic!("not started") };
        store.generation_ensure_history_ids(&owner).unwrap();
        let pinned = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        assert_eq!(store.active_revision_readers(), 1);
        let response = Arc::new(Response::new(pinned, "synthetic-reply".into()));
        assert_eq!(store.active_revision_readers(), 0, "the network wait must not pin the database");
        // The preview of a stream lives as long as its network does.
        let current = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let (cancel, limits) = (Cancellation::new(), OwnerLimits::production().response);
        let Ok(Previewed::Ready(mut preview)) = response.preview(current, 0, limits, &cancel, None, false)
            else { panic!("the preview must be ready") };
        assert_eq!(store.active_revision_readers(), 0, "the stream must not pin the database");
        let received = Ir::Text(Text::from_str("Reply.", &Budget::new(limits, cancel.flag()).unwrap()).unwrap());
        assert_eq!(preview.process(&received, 4096, None, None).unwrap_or_else(|_| panic!("{shown}")).0, shown);
    }
}

// The scripts of a stream read the messages from a copy. Without a place for it the text is kept but not shown, and the
// scripts run once the reply is complete.
#[tokio::test]
async fn a_stream_whose_messages_cannot_be_copied_stores_its_processed_reply() {
    let end = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"Raw"},"done":false})), None),
        (stream_line(&json!({"message":{"content":" text."},"done":true})), Some(end.clone())),
    ])]).await;
    // More than a copy holds in memory.
    let unread = json!({"promptName":"a".repeat(5 << 20)});
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},
        "messages":[{"role":"char","data":"First.","chatId":"first","promptInfo":unread}, {"role":"user","data":"Last.","chatId":"last"}],
        "character":{"customscript":[output_rule("^Raw", "{{previous_chat_log::0}}")]}}));
    harness.page_history();
    let scratch = harness.store.repository_root().join("external-storage").join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::remove_dir(&scratch).unwrap();
    std::fs::write(&scratch, "").unwrap();
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    let kept = tokio::time::timeout(std::time::Duration::from_secs(10), live.wait_for_publication(0)).await;
    assert!(kept.expect("the stream must go on"));
    assert_eq!((live.checkpoint_snapshot().unwrap().1.text.as_ref(), live.newest()), ("Raw", None));
    end.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(harness.messages().last().unwrap()["data"], "First. text.");
}

#[test]
fn streamed_send_preview_has_a_fresh_work_interval() {
    use super::{ollama_decode::Cancellation, owner_response::{Previewed, Refusal, Response}};
    use risunest_ir::{Text, Value as Ir};

    let mut harness = output_harness("http://127.0.0.1:9", &json!({}));
    let pinned = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    let current = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    let cancel = Cancellation::new();
    let mut limits = OwnerLimits::production();
    limits.response.max_work = 128 * 1024;
    let budget = Budget::new(limits.compat, cancel.flag()).unwrap();
    let response = Arc::new(Response::new(pinned, "synthetic-streamed-reply".into()));
    let Ok(Previewed::Ready(mut preview)) = response.preview(current, 0, limits.response, &cancel, None, false)
        else { panic!("preview context must fit") };
    let mut cumulative = "x".repeat(1024);
    let mut previous: Option<String> = None;
    for frame in 0..192 {
        cumulative.push('x');
        let snapshot = Ir::Text(Text::from_str(&cumulative, &budget).unwrap());
        let (rendered, _) = preview.process(&snapshot, 4096, previous.as_deref(), None).unwrap_or_else(|error| match error {
            Refusal::Cancelled => panic!("preview unexpectedly cancelled at frame {frame}"),
            Refusal::Failed(failure) => panic!("preview failed at frame {frame}: {failure:?}"),
        });
        assert_eq!(rendered, cumulative, "frame {frame}");
        previous = Some(rendered);
    }
}

fn stream_step_bytes(step: &Value) -> Vec<u8> {
    match step.get("lines") {
        Some(lines) => lines.as_array().unwrap().iter().flat_map(stream_line).collect(),
        None => serde_json::from_value(step["bytes"].clone()).unwrap(),
    }
}

fn assert_stream_request_matches(server: &loopback::Server, entry: &Value) {
    let id = entry["id"].as_str().unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{id}");
    let request = &requests[0];
    assert_eq!(request.method, entry["request"]["method"].as_str().unwrap(), "{id}");
    assert_eq!(request.path, entry["request"]["path"].as_str().unwrap(), "{id}");
    assert_eq!(request.body, entry["request"]["body"].as_str().unwrap().as_bytes(), "{id}");
}

async fn compare_early_stream_close(entry: &Value) {
    let id = entry["id"].as_str().unwrap();
    let stop = entry["stopBefore"].as_u64().map(|index| index as usize);
    let recorded = entry["steps"].as_array().unwrap();
    let gates: Vec<Arc<Notify>> = recorded.iter().map(|_| Arc::default()).collect();
    let steps = recorded.iter().zip(&gates).map(|(step, gate)| (stream_step_bytes(step), Some(gate.clone()))).collect();
    let server = serve(vec![Reply::Stream(steps)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":entry["rules"]}}));
    let mut ready = harness.ready().await;
    ready.set_streaming();
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let scope = owner::scope(&harness.store).unwrap();
    let live = owner::stream_output(&scope, &ticket).unwrap();
    let (revision, rows) = (harness.store.revision().unwrap(), harness.messages());
    assert!(live.newest().is_none(), "{id}");
    let shown = entry["streamingStates"].as_array().unwrap();
    let count = stop.unwrap_or(recorded.len() - 1);
    assert_eq!(shown.len(), count + 1, "{id}");
    for (gate, expected) in gates[..count].iter().zip(&shown[1..]) {
        gate.notify_one();
        let expected = expected.as_str().unwrap();
        assert_eq!(&*wait_for_live_text(&live, |current| current == expected).await, expected, "{id}");
        assert_eq!(harness.store.revision().unwrap(), revision, "{id}");
        assert_eq!(harness.store.generation_status(&ticket).unwrap().checkpoint.0, 0, "{id}");
    }
    if stop.is_some() { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
    else { gates[count].notify_one(); }
    let execution = finish(task).await;
    let evidence = harness.evidence(&ticket);
    assert_eq!(evidence.dispatch, DispatchState::Issued, "{id}");
    assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 1, "{id}");
    if stop.is_some() {
        assert_eq!((phase(&execution), evidence.cancel_decision), (Phase::Cancelled, Some(CancelReason::User)), "{id}");
        server.stream_closed().await;
    } else {
        assert_eq!(phase(&execution), Phase::Failed, "{id}");
        assert_eq!(evidence.failure, failure("sdk", None, Some("sdk-iterator")), "{id}");
        let message = execution.diagnostic.as_ref().and_then(|diagnostic| diagnostic.message.as_deref()).expect("SDK failure text");
        assert_eq!(String::from_utf16_lossy(message), entry["outcome"]["error"].as_str().unwrap(), "{id}");
    }
    if count != 0 {
        let expected = entry["storedRow"]["text"].as_str().unwrap();
        assert_output_row(&harness, &ticket, &execution, expected);
        assert_eq!(harness.store.revision().unwrap(), revision + 1, "{id}");
    } else {
        assert_eq!(evidence.status.checkpoint.0, 0, "{id}");
        assert!(execution.output.is_none(), "{id}");
        assert_eq!((harness.store.revision().unwrap(), harness.messages()), (revision, rows), "{id}");
    }
    assert!(owner::stream_output(&scope, &ticket).is_none(), "{id}");
    assert_stream_request_matches(&server, entry);
}

#[tokio::test]
#[ignore = "run with a fresh TypeScript Ollama stream capture"]
async fn streamed_send_owner_matches_the_typescript_ollama_oracle() {
    let path = std::env::var_os("RISUNEST_OLLAMA_STREAM_ORACLE").expect("fresh stream oracle path");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    assert_eq!(oracle["complete"], true);
    assert_eq!(oracle["baseFile"], "tests/fixtures/native-generation/ollama-text.json");
    let cases = oracle["cases"].as_array().unwrap();
    for id in ["plain", "thinking", "multiple-lines-and-split-utf8", "output-regex", "output-emotion", "provider-cbs"] {
        let entry = cases.iter().find(|entry| entry["id"] == id).unwrap();
        let release = Arc::new(Notify::new());
        let steps = entry["steps"].as_array().unwrap().iter().enumerate().map(|(index, step)| {
            // Keep the first complete read observable. Subsequent fragments may arrive while its pacing interval runs.
            (stream_step_bytes(step), (index == 1).then(|| release.clone()))
        }).collect();
        let server = serve(vec![Reply::Stream(steps)]).await;
        let mut settings = json!({"root":{"useStreaming":true},"character":{"customscript":entry["rules"]}});
        if id == "output-emotion" {
            settings["character"]["emotionImages"] = entry["emotionImages"].clone();
        }
        if let Some(initial) = entry["counter"].get("initial") {
            settings["conversation"] = json!({"scriptstate":{"preserve":"value","$n":initial}});
        }
        let mut harness = output_harness(&server.origin, &settings);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let revision = harness.store.revision().unwrap();
        let preview = live_text(&live).await;
        let recorded = entry["streamingStates"].as_array().unwrap();
        let preview_at = recorded.iter().position(|value| value.as_str() == Some(&*preview)).unwrap();
        assert!(preview_at > 0 && preview_at < recorded.len() - 1, "{id}: unexpected preview {preview:?}");
        assert_eq!(harness.store.revision().unwrap(), revision, "{id}");
        assert_eq!(harness.messages().len(), harness.message_count, "{id}");
        assert_eq!(harness.store.generation_status(&ticket).unwrap().checkpoint.0, 0, "{id}");
        if let Some(initial) = entry["counter"].get("initial") {
            assert_eq!(&harness.conversation()["scriptstate"]["$n"], initial, "{id}");
        }
        if id == "output-emotion" {
            let held = live.emotions().expect("held stream emotions");
            assert_eq!(json!(held.names), entry["heldEmotions"], "{id}");
            assert_eq!(held.count, held.names.len() as u64, "{id}");
        }
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {:?}", execution.diagnostic);
        let stored = entry["storedRow"]["text"].as_str().unwrap();
        assert_output_row(&harness, &ticket, &execution, stored);
        assert!(owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).is_none(), "{id}");
        assert_eq!(harness.store.revision().unwrap(), revision + 1, "{id}");
        if let Some(expected) = entry["counter"].get("stored") {
            assert_eq!(&harness.conversation()["scriptstate"]["$n"], expected, "{id}");
        }
        if id == "output-emotion" {
            let settled = execution.stream_emotions.as_ref().expect("settled stream emotions");
            assert_eq!(json!(settled.names), entry["settledEmotions"], "{id}");
            assert_eq!(settled.count, settled.names.len() as u64, "{id}");
            assert!(execution.emotions.is_empty(), "{id}: duplicated buffered emotions");
        }
        assert_stream_request_matches(&server, entry);
    }
    for id in ["stop-before-0", "stop-before-1", "stop-before-2", "error-before-text",
        "provider-error", "eof-without-done", "eof-mid-line"] {
        compare_early_stream_close(cases.iter().find(|entry| entry["id"] == id).unwrap()).await;
    }
    compare_escaped_stream_setting(cases.iter().find(|entry| entry["id"] == "escape-output").unwrap()).await;
    for id in ["remove-incomplete", "remove-incomplete-thinking"] {
        compare_trimmed_stream(cases.iter().find(|entry| entry["id"] == id).unwrap()).await;
    }
}

// The character escapes its output, so the send is buffered: no live reply, the buffered request, the escaped row.
async fn compare_escaped_stream_setting(entry: &Value) {
    let id = entry["id"].as_str().unwrap();
    let release = Arc::new(Notify::new());
    let content = serde_json::to_string(&entry["buffered"]).unwrap();
    let server = serve(vec![gated(&release, reply(&content, None))]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},
        "character":{"escapeOutput":true,"customscript":entry["rules"]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    assert!(owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).is_none(), "{id}");
    assert_eq!(entry["streamingStates"], json!([]), "{id}");
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{id}: {:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, entry["storedRow"]["text"].as_str().unwrap());
    assert_stream_request_matches(&server, entry);
}

// Each step is held until the previous published state is seen, so every TS state after the empty row is compared.
async fn compare_trimmed_stream(entry: &Value) {
    let id = entry["id"].as_str().unwrap();
    let recorded = entry["steps"].as_array().unwrap();
    let gates: Vec<Arc<Notify>> = recorded.iter().map(|_| Arc::default()).collect();
    let steps = recorded.iter().zip(&gates).map(|(step, gate)| (stream_step_bytes(step), Some(gate.clone()))).collect();
    let server = serve(vec![Reply::Stream(steps)]).await;
    let mut root = entry["root"].clone();
    root["useStreaming"] = json!(true);
    let mut harness = output_harness(&server.origin, &json!({"root":root,"character":{"customscript":entry["rules"]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    let shown = entry["streamingStates"].as_array().unwrap();
    assert_eq!(shown.len(), recorded.len() + 1, "{id}");
    // The last state is the terminal step's, which the stored row carries.
    for (gate, expected) in gates.iter().zip(&shown[1..recorded.len()]) {
        gate.notify_one();
        let expected = expected.as_str().unwrap();
        assert_eq!(&*wait_for_live_text(&live, |current| current == expected).await, expected, "{id}");
    }
    gates[recorded.len() - 1].notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{id}: {:?}", execution.diagnostic);
    let stored = entry["storedRow"]["text"].as_str().unwrap();
    assert_eq!(shown.last().unwrap(), stored, "{id}");
    assert_output_row(&harness, &ticket, &execution, stored);
    assert_stream_request_matches(&server, entry);
}

#[tokio::test]
async fn wire_request_matches_the_typescript_oracle_and_ignores_settings_changed_after_ready() {
    let server = serve(vec![reply(r#""Synthetic response.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    assert_eq!(ready.config().model_label(), "synthetic-model");
    let ticket = ready.ticket().clone();
    let changed = [("ollamaURL", json!("http://127.0.0.1:9")), ("ollamaModel", json!("changed-model")), ("ollamaThinkingMode", json!("on")), ("useStreaming", json!(true))];
    harness.commit(WorkingSetCommit { root_mutations: Some(changed.into_iter().map(|(key, value)| RootMutation::Set { key: key.into(), value }).collect()), ..Default::default() });
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/chat");
    assert_eq!(requests[0].header("user-agent"), Some(USER_AGENT));
    assert_eq!(std::str::from_utf8(&requests[0].body).unwrap(), ORACLE_REQUEST);
    assert_output_row(&harness, &ticket, &execution, "Synthetic response.");
}

#[tokio::test]
async fn the_openai_owner_commits_the_provider_label_and_keeps_failure_text_live() {
    use super::openai_transport::tests::{completion, config, messages, KEY};
    use super::ollama_decode::{tests as wire, Cancellation};

    let good = || Reply::Respond { status: "200 OK", body: completion() };
    let unavailable = || Reply::Respond { status: "503 Service Unavailable", body: br#"{"error":{"message":"Synthetic unavailable."}}"#.to_vec() };
    let invalid_json = || Reply::Respond { status: "502 Bad Gateway", body: b"Synthetic invalid JSON.".to_vec() };
    let rejected = || Reply::Respond { status: "401 Unauthorized", body: json!({"error": {"message": format!("Invalid key: {KEY}")}}).to_string().into_bytes() };
    for (replies, retries, expected_requests, expected) in [
        (vec![good()], 2, 1, Phase::Completed),
        (vec![unavailable(), invalid_json(), good()], 2, 3, Phase::Completed),
        (vec![unavailable(), invalid_json(), rejected()], 2, 3, Phase::Failed),
        (vec![rejected()], 0, 1, Phase::Failed),
    ] {
        let server = serve(replies).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let budget = wire::budget(&Cancellation::new());
        ready.set_openai_config(config(&format!("{}{}", server.origin, "/v1/chat/completions"), json!({"requestRetrys": retries}), &budget), messages(&budget));
        let before = harness.messages();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), expected);
        let requests = server.requests();
        assert_eq!(requests.len(), expected_requests);
        for request in &requests {
            assert_eq!(request.path, "/v1/chat/completions");
            assert_eq!(request.header("authorization"), Some(format!("Bearer {KEY}").as_str()));
            assert_eq!(request.body, requests[0].body);
        }
        let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
        assert_eq!(stored.dispatch_attempts as usize, expected_requests);
        assert_eq!(stored.dispatch_id, execution.dispatch_id);
        if expected == Phase::Completed {
            let rows = harness.messages();
            assert_eq!(&rows[..before.len()], before);
            assert_eq!(rows.len(), before.len() + 1);
            let row = rows.last().unwrap();
            assert_eq!(row["data"], "Synthetic reply.");
            assert_eq!(row["generationInfo"]["model"], "custom-synthetic-proxy-model");
            assert_eq!(row["chatId"], execution.result.unwrap().message_id);
            assert!(execution.output.is_some());
        } else {
            assert_eq!(harness.messages(), before);
            assert!(execution.output.is_none());
            let diagnostic = execution.diagnostic.unwrap();
            assert_eq!(diagnostic.failure.category, "http");
            assert_eq!(diagnostic.failure.http_status, Some(401));
            assert_eq!(diagnostic.prefix, Some("httpError"));
            assert_eq!(String::from_utf16_lossy(&diagnostic.message.unwrap()), "Invalid key: [redacted]");
            assert_eq!(harness.evidence(&ticket).failure, Some(diagnostic.failure));
        }
        let journal = journal(&harness.store);
        for text in [KEY, &server.origin, "Invalid key", "httpError"] {
            assert!(!journal.contains(text));
        }
    }
}

const ANTHROPIC_CAPTURE: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/send.expected.json");
const ANTHROPIC_CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/send.cases.json");

fn anthropic_wire(request: &loopback::Request, captured: &Value, key: &str, id: &str) {
    use sha2::{Digest, Sha256};
    assert_eq!(Some(request.method.as_str()), captured["method"].as_str(), "{id}");
    assert_eq!(Some(request.path.as_str()), captured["wire"]["path"].as_str(), "{id}");
    let body = &captured["body"];
    if let Some(body) = body.as_str() {
        assert_eq!(request.body, body.as_bytes(), "{id}");
    } else {
        assert_eq!(Some(request.body.len() as u64), body["bytes"].as_u64(), "{id}");
        assert_eq!(hex::encode(Sha256::digest(&request.body)), body["sha256"], "{id}");
    }
    for pair in captured["wire"]["headers"].as_array().unwrap() {
        let name = pair[0].as_str().unwrap();
        if name != "x-api-key" && name != "anthropic-dangerous-direct-browser-access" {
            assert_eq!(request.header(name), pair[1].as_str(), "{id}: {name}");
        }
    }
    // Fetch Headers in the Tauri plugin sends absent and null header values as strings.
    assert_eq!(request.header("x-api-key"), Some(key), "{id}");
    assert_eq!(request.header("anthropic-dangerous-direct-browser-access"), None, "{id}");
}

const BEDROCK_KEY: &str = "synthetic-an15-id:synthetic-an15-secret:us-east-1";

fn bedrock_oracle() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/bedrock-send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/bedrock-send.expected.json"),
    )
}

#[tokio::test]
async fn bedrock_reserved_send_matches_the_typescript_oracle() {
    use super::{anthropic_keepalive::tests::Driven, anthropic_transport::tests::completion};

    let (definitions, oracle) = bedrock_oracle();
    let first = &oracle["cases"][0]["result"];
    let cases = definitions["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for (definition, record) in cases.iter().zip(oracle["cases"].as_array().unwrap()) {
        assert_eq!(definition["id"], record["id"]);
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let capture = &result["requests"];
        let count = capture["count"].as_u64().unwrap() as usize;
        let now_ms = definition["nowMs"].as_i64().unwrap();
        let reply = &definition["replies"][0];
        let status = match reply["status"].as_u64().unwrap_or(200) {
            200 => "200 OK",
            529 => "529 Overloaded",
            status => panic!("{id}: unexpected fixture status {status}"),
        };
        let body = reply.get("body").cloned().unwrap_or_else(|| completion("Synthetic reply.")).to_string();
        let server = serve((0..count).map(|_| Reply::Respond { status, body: body.as_bytes().to_vec() }).collect()).await;
        let driven = Driven::new(&server.origin, now_ms);
        let mut database = buffered_oracle_database(first, result, &server.origin);
        let invalid = definition["credential"] == "invalid";
        database["claudeAPIKey"] = json!(if invalid { "invalid" } else { BEDROCK_KEY });
        // A stale root and unused Messages options must not override the bound Bedrock preset.
        database["aiModel"] = json!("claude-sonnet-4-6");
        database["claudeBatching"] = json!(true);
        database["modules"] = json!([{"id":"tool","mcp":{"url":"internal:dice"}}]);
        database["enabledModules"] = json!(["tool"]);
        let mut harness = setup_database(database);
        let (ticket, streaming, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, None).unwrap();
        assert!(!streaming, "{id}");
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        ready.set_bedrock_test_origin(&server.origin, now_ms);
        let registry = crate::native_mcp::McpOwner::default();
        ready.attach_tools(registry.clone());
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), count, "{id}: {execution:?}");
        assert!(!driven.holds_request(), "{id}: registered a Bedrock keep-alive");
        for (index, request) in requests.iter().enumerate() {
            let tape = capture["tape"].as_array().unwrap();
            let expected = &tape[if tape.len() == 1 { 0 } else { index }];
            assert_eq!(Some(request.method.as_str()), expected["method"].as_str(), "{id}");
            assert_eq!(Some(request.path.as_str()), expected["wire"]["path"].as_str(), "{id}");
            assert_eq!(request.body, expected["body"].as_str().unwrap().as_bytes(), "{id}");
            assert_eq!(request.header("x-api-key"), None, "{id}");
            assert_eq!(request.header("host"), Some("bedrock-runtime.us-east-1.amazonaws.com"), "{id}");
            for pair in expected["headers"].as_array().unwrap() {
                let name = pair[0].as_str().unwrap().to_ascii_lowercase();
                assert_eq!(request.header(&name), pair[1].as_str(), "{id}: {name}");
            }
        }
        assert_buffered_output(&harness, &execution, &result["stored"]["outputs"][0], id);
        assert_eq!(harness.messages().len() as u64, result["stored"]["messageCount"].as_u64().unwrap(), "{id}");
        if definition["failure"] == true {
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            let message = String::from_utf16_lossy(&execution.diagnostic.unwrap().message.unwrap());
            if invalid {
                let thrown = result["thrown"].as_str().unwrap();
                assert_eq!(message, thrown.strip_prefix("Error: ").unwrap_or(thrown), "{id}");
            } else {
                assert_eq!(message, result["alerts"][0]["text"], "{id}");
            }
        }
    }
}

#[tokio::test]
async fn bedrock_scrubs_echoed_credentials_and_signatures() {
    let (definitions, oracle) = bedrock_oracle();
    let first = &oracle["cases"][0]["result"];
    let headers = first["requests"]["tape"][0]["headers"].as_array().unwrap();
    let auth = headers.iter().find(|pair| pair[0].as_str().unwrap().eq_ignore_ascii_case("authorization")).unwrap()[1].as_str().unwrap();
    let signature = auth.rsplit_once("Signature=").unwrap().1;
    let text = format!("{} / {signature}", BEDROCK_KEY.replace(':', " / "));
    for success in [false, true] {
        let body = if success { super::anthropic_transport::tests::completion(&text) } else { json!({"error": text}) };
        let server = serve(vec![Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() }]).await;
        let mut database = buffered_oracle_database(first, first, &server.origin);
        database["claudeAPIKey"] = json!(BEDROCK_KEY);
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        ready.set_bedrock_test_origin(&server.origin, definitions["cases"][0]["nowMs"].as_i64().unwrap());
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(server.requests()[0].header("authorization"), Some(auth));
        let shown = if success {
            assert_eq!(phase(&execution), Phase::Completed);
            harness.messages().last().unwrap()["data"].as_str().unwrap().to_owned()
        } else {
            assert_eq!(phase(&execution), Phase::Failed);
            String::from_utf16_lossy(&execution.diagnostic.unwrap().message.unwrap())
        };
        assert!(shown.contains("[redacted] / [redacted] / [redacted] / [redacted]"));
        let journal = journal(&harness.store);
        for needle in BEDROCK_KEY.split(':').chain([signature]) {
            assert!(!shown.contains(needle) && !journal.contains(needle));
        }
    }
}

#[tokio::test]
async fn buffered_anthropic_reserved_send_matches_the_typescript_request_oracle() {
    use super::anthropic_transport::tests::{completion, shipped_oai2_template, KEY, PROXY_KEY};

    let (definitions, oracle) = buffered_oracle(ANTHROPIC_CASES, ANTHROPIC_CAPTURE);
    let first = &oracle["cases"][0]["result"];
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        assert_eq!(definition["id"], record["id"]);
        let id = record["id"].as_str().unwrap();
        let proxy = definition["preset"]["aiModel"] == "reverse_proxy";
        let result = &record["result"];
        let server = serve(result["requests"]["tape"].as_array().unwrap().iter().enumerate().map(|(index, _)| {
            let response = definition["replies"][index].get("body").cloned().unwrap_or_else(|| completion("Synthetic reply."));
            Reply::Respond { status: "200 OK", body: response.to_string().into_bytes() }
        }).collect()).await;

        let mut database = buffered_oracle_database(first, result, &server.origin);
        // The bound preset owns routing and projection even when the root mirrors are stale.
        database["aiModel"] = json!("ollama-hosted");
        database["customAPIFormat"] = json!(0);
        if database["claudeAPIKey"] == "<redacted>" { database["claudeAPIKey"] = json!(KEY); }
        if proxy {
            assert_eq!(database["botPresets"][0]["proxyKey"], "<redacted>");
            database["botPresets"][0]["proxyKey"] = json!(PROXY_KEY);
            database["proxyKey"] = json!("synthetic-stale-root-key");
            database["forceReplaceUrl"] = json!(format!("{}/stale-root", server.origin));
        }
        if definition["shippedPreset"] == true {
            let template = shipped_oai2_template(&database["botPresets"][0]["promptTemplate"]);
            database["promptTemplate"] = template.clone();
            database["botPresets"][0]["promptTemplate"] = template;
        }
        let mut harness = setup_database(database);
        harness.intent.host = Some(output_host(false));
        harness.intent.host.as_mut().unwrap().cbs = Some(page_cbs());

        let key = match definition["credential"].as_str() {
            Some("missing") => "undefined",
            Some("empty") => "",
            Some("null") => "null",
            _ if proxy => PROXY_KEY,
            _ => KEY,
        };
        for (index, captured) in result["requests"]["tape"].as_array().unwrap().iter().enumerate() {
            let mut ready = harness.ready().await;
            assert_eq!(server.requests().len(), index, "{id}: preparing sent a request");
            if !proxy { ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin)); }
            let execution = finish(harness.execute(ready)).await;
            let requests = server.requests();
            assert_eq!(requests.len(), index + 1, "{id}: {execution:?}");
            anthropic_wire(&requests[index], captured, key, id);
            assert_buffered_output(&harness, &execution, &result["stored"]["outputs"][index], id);

            if let Some(follow_up) = definition["followUp"].as_str().filter(|_| index == 0) {
                harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange {
                    character_id: "character".into(), conversation_id: "conversation".into(),
                    start: harness.messages().len() as i64, delete_count: 0, conversation: None, configured_index: None,
                    messages: vec![json!({"role":"user","data":follow_up,"chatId":"follow-up"})], patch: None,
                }]), ..Default::default() });
                harness.message_count = harness.messages().len();
            }
        }
        assert_eq!(harness.messages().len() as u64, result["stored"]["messageCount"].as_u64().unwrap(), "{id}");
        if let Some(last_memory) = result["stored"].get("lastMemory") {
            assert_eq!(harness.conversation()["lastMemory"], *last_memory, "{id}");
        }
    }
}

// A request its provider's builder or the HTTP layer cannot form fails the reserved send when the owner dispatches it,
// with their reason, and no request leaves.
#[tokio::test]
async fn a_request_the_provider_cannot_build_fails_at_dispatch_without_a_request() {
    use crate::persistent_store::generation::preparation_tests::database;
    let server = serve(Vec::new()).await;
    let completions = format!("{}/v1/chat/completions", server.origin);
    let fixture = format!("{}/fixture", server.origin);
    let userinfo = server.origin.replacen("http://", "http://user:password@", 1);
    let openai = |extra: Value| {
        let mut data = database(&json!({"root":{"additionalParams":extra}}));
        data["botPresets"][0]["aiModel"] = json!("reverse_proxy");
        data["botPresets"][0]["forceReplaceUrl"] = json!(completions);
        data
    };
    // A reverse proxy in the Anthropic format, whose model and format the bound preset owns.
    let proxy = |extra: Value, url: &str, messages: Option<Value>| {
        let mut patch = json!({
            "root":{"aiModel":"ollama-hosted","customAPIFormat":0,"additionalParams":extra},
            "preset":{"aiModel":"reverse_proxy","customAPIFormat":2,"forceReplaceUrl":url,"customProxyRequestModel":"synthetic-proxy-claude"},
        });
        if let Some(messages) = messages { patch["messages"] = messages; }
        database(&patch)
    };
    let custom = |extra: Value, url: &str| proxy(extra, url, None);
    let mut invalid_schema = openai(json!([]));
    invalid_schema["botPresets"][0]["jsonSchemaEnabled"] = json!(true);
    invalid_schema["botPresets"][0]["jsonSchema"] = json!("{");
    let cases = [
        ("invalid schema", invalid_schema, failure("type", Some("json-schema"), Some("request"))),
        ("openai receiver", openai(json!([["model.x","true"]])), failure("type", Some("openai-request"), Some("request"))),
        ("custom receiver", custom(json!([["model.label","true"]]), &fixture), failure("type", Some("anthropic-request"), Some("request"))),
        ("custom header name", custom(json!([["header::x-\u{e9}","text"]]), &fixture), failure("type", Some("header-name"), Some("request"))),
        ("custom header token", custom(json!([["header::x invalid","text"]]), &fixture), failure("type", Some("header-name"), Some("request"))),
        ("custom header value", custom(json!([["header::x-trace","first\nsecond"]]), &fixture), failure("type", Some("header-value"), Some("request"))),
        ("custom header size", custom(json!([["header::x-trace", "a".repeat(64 * 1024)]]), &fixture), failure("limit", Some("request-header-bytes"), None)),
        ("custom streaming", custom(json!([["stream","true"]]), &fixture), failure("type", Some("anthropic-request"), Some("request"))),
        ("custom url", custom(json!([]), &format!("{userinfo}/")), failure("network", None, Some("request"))),
    ];
    let mut observed = Vec::new();
    for (label, data, expected) in cases {
        let mut harness = setup_database(data);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        observed.push((label, phase(&execution), harness.evidence(&ticket).failure, expected));
    }
    let mismatched: Vec<_> = observed.iter().filter(|(_, phase, failure, expected)| *phase != Phase::Failed || failure != expected).collect();
    assert!(mismatched.is_empty(), "{mismatched:#?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn streamed_anthropic_reserved_send_persists_thinking_and_its_exact_output_receipt() {
    use super::anthropic_transport::tests::{KEY, PROXY_KEY};

    let (_, oracle) = buffered_oracle(ANTHROPIC_CASES, ANTHROPIC_CAPTURE);
    let records = oracle["cases"].as_array().unwrap();
    let frame = |delta: Value| format!("data: {}\n\n", json!({"type":"content_block_delta","delta":delta})).into_bytes();
    let preview = "<Thoughts>\nA thought.</Thoughts>\n\nVisible";
    for (id, phase_expected, retry) in [
        ("adaptive-opus", Phase::Completed, false),
        ("budget-thinking", Phase::Cancelled, false),
        ("reverse-proxy-autofill", Phase::Failed, false),
        ("reverse-proxy-no-autofill", Phase::Completed, true),
    ] {
        let result = &records.iter().find(|row| row["id"] == id).unwrap()["result"];
        let release = Arc::new(Notify::new());
        let mut first = frame(json!({"type":"thinking_delta","thinking":"A thought."}));
        first.extend(frame(json!({"type":"text_delta","text":"Visible"})));
        // The failed case drops an already accepted response after the user has seen the preview.
        let tail = if phase_expected == Phase::Failed { b": ping\n\n".to_vec() } else { frame(json!({"type":"text_delta","text":" reply."})) };
        let mut replies = Vec::new();
        if retry { replies.push(Reply::Respond { status: "500 Internal Server Error", body: b"Temporarily unavailable".to_vec() }); }
        replies.push(Reply::EventStream { content_type: None, steps: vec![(first, None), (tail, Some(release.clone()))],
            interrupted: phase_expected == Phase::Failed });
        let server = serve(replies).await;
        let mut database = buffered_oracle_database(&records[0]["result"], result, &server.origin);
        let proxy = database["botPresets"][0]["aiModel"] == "reverse_proxy";
        database["useStreaming"] = json!(true);
        database["requestRetrys"] = json!(1);
        database["claudeAPIKey"] = json!(KEY);
        if proxy { database["botPresets"][0]["proxyKey"] = json!(PROXY_KEY); }
        let mut harness = setup_database(database);
        let ticket = harness.reserve();
        harness.commit(WorkingSetCommit { root_mutations: Some(vec![
            RootMutation::Set { key: "useStreaming".into(), value: json!(false) },
        ]), ..Default::default() });
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        if !proxy { ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin)); }
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).expect("stream reserved");
        assert_eq!(&*wait_for_live_text(&live, |text| text == preview).await, preview, "{id}");
        if phase_expected == Phase::Cancelled { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        else { release.notify_one(); }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), phase_expected, "{id}: {execution:?}");
        let text = if phase_expected == Phase::Completed { format!("{preview} reply.") } else { preview.into() };
        let model = result["stored"]["outputs"][0]["generationInfo"]["model"].as_str().unwrap();
        assert_labeled_output_row(&harness, &ticket, &execution, &text, model);

        let requests = server.requests();
        assert_eq!(requests.len(), 1 + usize::from(retry), "{id}");
        assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts as usize, requests.len());
        let mut expected = result["requests"]["tape"][0].clone();
        let body = expected["body"].as_str().unwrap().replace("\"stream\":false", "\"stream\":true");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["stream"], true);
        expected["body"] = json!(body);
        for request in &requests { anthropic_wire(request, &expected, if proxy { PROXY_KEY } else { KEY }, id); }
    }
}

#[tokio::test]
async fn buffered_anthropic_custom_api_applies_wire_overrides_and_scrubs_effective_keys() {
    use super::anthropic_transport::tests::{completion, PROXY_KEY};
    const OVERRIDE: &str = "synthetic-override-key";
    const TRACE: &str = "synthetic-ordinary-trace";
    const BEARER: &str = "synthetic-bearer-token";
    let capture: Value = serde_json::from_slice(ANTHROPIC_CAPTURE).unwrap();
    let cases = capture["cases"].as_array().unwrap();
    let proxy = cases.iter().find(|record| record["id"] == "reverse-proxy-no-autofill").unwrap();
    for (header, preset_key, status) in [
        ("header::x-api-key", Some(PROXY_KEY), "200 OK"),
        ("header::X-API-Key", Some(PROXY_KEY), "400 Bad Request"),
        ("header::Authorization", None, "200 OK"),
        ("header::aUtHoRiZaTiOn", None, "400 Bad Request"),
        ("header::x-route-key", Some(""), "200 OK"),
    ] {
        let replaced = header == "header::x-api-key";
        let combined = header == "header::X-API-Key";
        let bearer = header.eq_ignore_ascii_case("header::authorization");
        let successful = status == "200 OK";
        let response = if replaced { format!("{OVERRIDE} {TRACE} synthetic reply") }
            else if combined { format!("{PROXY_KEY} / {OVERRIDE} invalid request") }
            else if bearer && successful { format!("{BEARER} {TRACE} synthetic reply") }
            else if bearer { format!("{BEARER} invalid request") }
            else { format!("{TRACE} synthetic reply") };
        let body = if successful { completion(&response) } else { json!({"error":response}) };
        let server = serve(vec![Reply::Respond { status, body: body.to_string().into_bytes() }]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], &proxy["result"], &server.origin);
        database["requestRetrys"] = json!(0);
        database["applyAdditionalParamsToAll"] = json!(false);
        database["additionalParams"] = json!([
            ["top_k", "7"],
            ["metadata", r#"json::{"user_id":"synthetic-user"}"#],
            ["header::x-route", TRACE],
            [header, if bearer { format!("Bearer {BEARER}") } else { OVERRIDE.to_owned() }],
        ]);
        database["proxyKey"] = json!("synthetic-stale-root-key");
        let preset = database["botPresets"][0].as_object_mut().unwrap();
        if let Some(key) = preset_key { preset.insert("proxyKey".into(), json!(key)); } else { preset.shift_remove("proxyKey"); }
        let mut harness = setup_database(database);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{execution:?}");
        let request = &requests[0];
        assert_eq!(request.path, "/fixture/custom");
        let expected_key = match (replaced, combined) {
            (true, _) => OVERRIDE.to_owned(),
            (_, true) => format!("{PROXY_KEY}, {OVERRIDE}"),
            _ => String::new(),
        };
        assert_eq!(request.header("x-api-key"), Some(expected_key.as_str()));
        assert_eq!(request.header("x-route"), Some(TRACE));
        let expected_authorization = bearer.then(|| format!("Bearer {BEARER}"));
        assert_eq!(request.header("authorization"), expected_authorization.as_deref());
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["messages"][0]["content"], "Start");
        assert_eq!(body["top_k"], 7);
        assert_eq!(body["metadata"], json!({"user_id":"synthetic-user"}));
        if !successful {
            assert_eq!(phase(&execution), Phase::Failed);
            assert_eq!(harness.messages().len(), harness.message_count);
            let diagnostic = execution.diagnostic.unwrap();
            assert_eq!(diagnostic.prefix, None);
            let expected = if combined { r#"{"error":"[redacted] / [redacted] invalid request"}"# }
                else { r#"{"error":"[redacted] invalid request"}"# };
            assert_eq!(String::from_utf16_lossy(&diagnostic.message.unwrap()), expected);
        } else {
            let output = if replaced || bearer { format!("[redacted] {TRACE} synthetic reply") } else { response };
            assert_labeled_output_row(&harness, &ticket, &execution, &output, "custom-synthetic-proxy-claude");
        }
    }
}

#[tokio::test]
async fn buffered_anthropic_reserved_send_matches_the_typescript_owner_oracle() {
    use super::anthropic_transport::tests::{KEY, OWNER, OWNER_CASES};
    let (definitions, oracle) = buffered_oracle(OWNER_CASES.as_bytes(), OWNER.as_bytes());
    let first = &oracle["cases"][0]["result"];
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        assert_eq!(definition["id"], record["id"]);
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let capture = &result["requests"];
        let count = capture["count"].as_u64().unwrap() as usize;
        let stop = definition["action"] == "stop-held";
        let replies = if stop { vec![Reply::HoldHeaders] } else {
            let reply = &definition["replies"][0];
            let status = match reply["status"].as_u64().unwrap_or(200) {
                200 => "200 OK",
                400 => "400 Bad Request",
                500 => "500 Internal Server Error",
                529 => "529 Overloaded",
                status => panic!("{id}: unsupported fixture status {status}"),
            };
            let body = if reply["kind"] == "text" { reply["body"].as_str().unwrap().as_bytes().to_vec() }
                else { reply["body"].to_string().into_bytes() };
            (0..count).map(|_| Reply::Respond { status, body: body.clone() }).collect()
        };
        let server = serve(replies).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        database["claudeAPIKey"] = json!(KEY);
        let mut harness = setup_database(database);
        let original = harness.messages();
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
        let task = harness.execute(ready);
        if stop {
            server.seen().await;
            assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Failed }, "{id}");
        assert_eq!(harness.messages(), original, "{id}");
        assert!(execution.output.is_none(), "{id}");
        let attempts = harness.store.generation_execution(&ticket).unwrap().unwrap();
        assert_eq!(attempts.dispatch_attempts as usize, count, "{id}");
        assert_eq!(attempts.dispatch_id, execution.dispatch_id, "{id}");
        let requests = server.requests();
        assert_eq!(requests.len(), count, "{id}");
        for (request, expected) in requests.iter().zip(capture["tape"].as_array().unwrap()) {
            anthropic_wire(request, expected, KEY, id);
        }
        if stop {
            assert!(execution.diagnostic.is_none(), "{id}");
            continue;
        }
        let diagnostic = execution.diagnostic.unwrap_or_else(|| panic!("{id}: missing diagnostic"));
        assert_eq!(diagnostic.prefix, None, "{id}");
        let text = String::from_utf16_lossy(&diagnostic.message.unwrap());
        if id.starts_with("http-500-non-json") {
            assert_eq!(diagnostic.failure.http_status, Some(500), "{id}");
            assert!(text.contains("invalid JSON"), "{id}: {text}");
        } else {
            assert_eq!(text, result["alerts"][0]["text"], "{id}");
        }
    }
}

#[tokio::test]
async fn buffered_anthropic_extracts_the_key_of_the_bound_preset() {
    use super::anthropic_transport::tests::completion;

    let captured: Value = serde_json::from_slice(ANTHROPIC_CAPTURE).unwrap();
    let baseline = &captured["cases"][1]["result"];
    let response = r#"{"answer":"Extracted answer.","other":"Another value."}"#;
    for (enabled, extract, format, output) in [
        (true, Some("answer"), Some("other"), "Extracted answer."),
        (true, Some("{{getvar::field}}"), Some("other"), "Extracted answer."),
        (true, Some("answer"), None, "Extracted answer."),
        (true, Some(""), Some("answer"), response),
        (true, None, Some("answer"), response),
        (false, Some("answer"), Some("answer"), response),
    ] {
        let server = serve(vec![Reply::Respond { status: "200 OK", body: completion(response).to_string().into_bytes() }]).await;
        let mut database = buffered_oracle_database(&captured["cases"][0]["result"], baseline, &server.origin);
        database["characters"][0]["chats"][0]["scriptstate"] = json!({"$field":"answer"});
        let preset = database["botPresets"][0].as_object_mut().unwrap();
        preset.insert("jsonSchemaEnabled".into(), json!(enabled));
        for (field, value) in [("extractJson", extract), ("jsonSchema", format)] {
            if let Some(value) = value { preset.insert(field.into(), json!(value)); }
            else { preset.shift_remove(field); }
        }
        let mut harness = setup_database(database);
        let mut ready = harness.ready().await;
        ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed);
        assert_labeled_output_row(&harness, &ticket, &execution, output, "claude-sonnet-4-6");
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn anthropic_owner_uses_the_captured_retry_counts_and_waits() {
    use super::anthropic_transport::tests::{config, messages, oracle_file, OWNER, OWNER_CASES, KEY};
    use super::ollama_decode::{tests as wire, Cancellation};
    use std::time::Duration;

    for id in ["overload-zero", "overload-zero-half", "overload-default", "overload-half"] {
        let input = oracle_file(OWNER_CASES, id);
        let capture = oracle_file(OWNER, id);
        let expected = &capture["result"];
        let count = expected["requests"]["count"].as_u64().unwrap() as usize;
        let body = input["replies"][0]["body"].to_string().into_bytes();
        let replies = (0..count).map(|_| Reply::Respond { status: "529 Overloaded", body: body.clone() }).collect();
        let server = serve(replies).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let budget = wire::budget(&Cancellation::new());
        let cfg = config(format!("{}/v1/messages", server.origin), input["root"].clone(), &budget);
        ready.set_buffered_config(owner::CompatibleProvider::Anthropic(Box::new(cfg)), messages(&budget));
        let original = harness.messages();
        tokio::time::pause();
        let output = harness.execute(ready).await.unwrap();
        let ended = tokio::time::Instant::now();
        tokio::time::resume();
        assert_eq!(phase(&output), Phase::Failed, "{id}");
        let diagnostic = output.diagnostic.unwrap();
        assert_eq!(diagnostic.prefix, None, "{id}");
        assert_eq!(diagnostic.failure.http_status, Some(529), "{id}");
        assert_eq!(String::from_utf16_lossy(&diagnostic.message.unwrap()), expected["alerts"][0]["text"], "{id}");
        assert_eq!(harness.messages(), original, "{id}");
        let requests = server.requests();
        let arrivals = expected["requests"]["arrivalsAfterWaitMs"].as_array().unwrap();
        assert_eq!(requests.len(), count, "{id}");
        assert_eq!(arrivals.len(), count, "{id}: captured arrivals");
        // The policy test checks the exact delay. Loopback intervals also include I/O and durable dispatch work.
        for (observed, captured) in requests.windows(2).zip(arrivals.windows(2)) {
            let waited = observed[1].received.duration_since(observed[0].received);
            let delay = Duration::from_millis(captured[1].as_u64().unwrap() - captured[0].as_u64().unwrap());
            assert!((delay..delay * 2).contains(&waited), "{id}: interval {waited:?}, expected one {delay:?} delay");
            assert_eq!(observed[1].body, observed[0].body, "{id}");
        }
        let terminal_elapsed = ended - requests.last().unwrap().received;
        let overload_delay = Duration::from_millis(expected["requests"]["terminalWaitMs"].as_u64().unwrap());
        // The capture includes the final TypeScript sleep. The native owner settles without that sleep.
        assert!(terminal_elapsed < overload_delay, "{id}: final attempt added a wait ({terminal_elapsed:?})");
        let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
        assert_eq!(stored.dispatch_attempts as usize, count, "{id}");
        assert_eq!(stored.dispatch_id, output.dispatch_id, "{id}");
        let journal = journal(&harness.store);
        for private in [KEY, &server.origin, "Synthetic overload"] { assert!(!journal.contains(private), "{id}"); }
    }
}

#[tokio::test]
async fn anthropic_owner_commits_the_model_label_and_keeps_empty_content_an_ordinary_failure() {
    use super::anthropic_transport::tests::{completion, config, messages, KEY};
    use super::ollama_decode::{tests as wire, Cancellation};

    for successful in [true, false] {
        let second = if successful {
            Reply::Respond { status: "200 OK", body: completion("Synthetic reply.").to_string().into_bytes() }
        } else { Reply::Respond { status: "529 Overloaded", body: br#"{"error":"overload"}"#.to_vec() } };
        let server = serve(vec![Reply::Respond { status: "200 OK", body: br#"{"content":[],"note":"overload"}"#.to_vec() }, second]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let budget = wire::budget(&Cancellation::new());
        let cfg = config(format!("{}/v1/messages", server.origin), json!({"requestRetrys": 1, "antiServerOverloads": true}), &budget);
        ready.set_buffered_config(owner::CompatibleProvider::Anthropic(Box::new(cfg)), messages(&budget));
        let original = harness.messages();
        let output = finish(harness.execute(ready)).await;
        assert_eq!(server.requests().len(), 2);
        let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
        assert_eq!((stored.dispatch_id, stored.dispatch_attempts), (output.dispatch_id.clone(), 2));
        if successful {
            assert_eq!(phase(&output), Phase::Completed);
            assert_labeled_output_row(&harness, &ticket, &output, "Synthetic reply.", "claude-sonnet-4-6");
        } else {
            assert_eq!(phase(&output), Phase::Failed);
            assert_eq!(harness.messages(), original);
        }
        assert!(!journal(&harness.store).contains(KEY));
    }
}

#[tokio::test]
async fn anthropic_owner_stop_drops_the_held_exchange_without_a_reply_or_retry() {
    use super::anthropic_transport::tests::{config, messages};
    use super::ollama_decode::{tests as wire, Cancellation};
    use super::ollama_transport_tests::generation::loopback::{serve, Reply};

    let server = serve(|_, _| vec![Reply::HoldHeaders]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let budget = wire::budget(&Cancellation::new());
    let cfg = config(format!("{}/v1/messages", server.origin), json!({}), &budget);
    ready.set_buffered_config(owner::CompatibleProvider::Anthropic(Box::new(cfg)), messages(&budget));
    let original = harness.messages();
    let task = harness.execute(ready);
    server.seen().await;
    assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
    server.client_closed().await;
    let outcome = finish(task).await;
    assert_eq!(phase(&outcome), Phase::Cancelled);
    assert_eq!(harness.messages(), original);
    assert_eq!(server.requests().len(), 1);
    let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!(stored.dispatch_attempts, 1);
    assert_eq!(stored.dispatch_id, outcome.dispatch_id);
}

#[tokio::test]
async fn cancelling_between_openai_attempts_sends_no_next_request() {
    use super::openai_transport::tests::{config, messages};
    use super::ollama_decode::{tests as wire, Cancellation};

    let server = serve(vec![Reply::Respond { status: "503 Service Unavailable",
        body: br#"{"error":{"message":"Synthetic unavailable."}}"#.to_vec() }]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let budget = wire::budget(&Cancellation::new());
    ready.set_openai_config(config(&format!("{}/v1/chat/completions", server.origin), json!({}), &budget), messages(&budget));
    let (retrying, release) = hold_preparation(&harness, 2);
    let original = harness.messages();
    let task = harness.execute(ready);
    tokio::time::timeout(std::time::Duration::from_secs(30), retrying).await.unwrap().unwrap();
    assert_eq!(server.requests().len(), 1);
    let first = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!(first.dispatch_attempts, 1);
    assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
    release.send(()).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!((stored.dispatch_id, stored.dispatch_attempts), (first.dispatch_id, 1));
    assert_eq!(harness.messages(), original);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn echo_rejects_system_only_primary() {
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    use std::time::Duration;

    let server = serve(vec![]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "preset":{"aiModel":"echo_model","enableCustomFlags":true,"customFlags":[7]},
        "root":{"echoMessage":"Unexpected Echo answer.","echoDelay":0}
    }));
    harness.intent.host.as_mut().unwrap().plugins = Some(PluginCapture {
        settled: true, replacer_before_request: 1, ..Default::default()
    });
    let original = harness.messages();
    let mut ready = harness.ready().await;
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("missing Echo beforeRequest") };
    assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "replacerBeforeRequest");
    let reply = serde_json::from_value(json!({"id":id,"index":0,"last":true,
        "text":r#"{"ok":true,"value":[{"role":"system","content":"Synthetic instruction."}]}"#})).unwrap();
    port.exchange(consumer, true, Some(id), Some(reply), Duration::ZERO).await.unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Failed, "Echo primary accepted system-only messages");
    assert!(String::from_utf16_lossy(&execution.diagnostic.unwrap().message.unwrap()).contains("role"));
    assert_eq!(harness.messages(), original);
    assert!(server.requests().is_empty());
}

fn openai_retry_database(origin: &str) -> Value {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let mut database = buffered_oracle_database(&oracle["cases"][0]["result"], &oracle["cases"][0]["result"], origin);
    database["usePlainFetch"] = json!(true);
    database["requestRetrys"] = json!(2);
    database
}

// sendChat joins neighbouring system prompts before the request trigger edits the first message.
const OPENAI_RETRY_SYSTEM: &str = "Synthetic main.\n\nSynthetic description.\n\nSynthetic persona.";

fn install_request_trigger(harness: &mut Harness) {
    let triggers = json!([{"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2GetRequestState","index":"0","indexType":"value","outputVar":"initial","indent":0},
        {"type":"v2ConcatString","source1":"initial","source1Type":"var","source2":" [request]","source2Type":"value","outputVar":"updated","indent":0},
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"updated","valueType":"var","indent":0}
    ]}]);
    harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
        key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(), value: triggers,
    }]), ..Default::default() });
}

#[tokio::test]
async fn request_trigger_reads_the_captured_click_but_output_trigger_has_no_id() {
    for (click, expected) in [(Some("reply-click"), "Request reply-click"), (None, "Request null")] {
        let server = serve(vec![reply(r#""Synthetic response.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"triggerscript":[
            {"type":"request","comment":"","conditions":[],"effect":[
                {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Request {{triggerid}}","valueType":"value","indent":0}
            ]},
            {"type":"output","comment":"","conditions":[],"effect":[
                {"type":"v2SetVar","operator":"=","var":"outputId","valueType":"value","value":"Output {{trigger_id}}","indent":0}
            ]}
        ]}}));
        harness.intent.host.as_mut().unwrap().cbs = Some(crate::cbs_records::CbsHost {
            screen_width: 390, screen_height: 844, app_version: "2.1.3".into(), language: "ko".into(), browser_language: "en-US".into(),
            trigger_id: click.map(String::from), locale_formats: None,
        });
        let ready = harness.ready().await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["messages"][0]["content"], expected);
        assert_eq!(harness.conversation()["scriptstate"]["$outputId"], "Output null");
    }
}

#[tokio::test]
async fn ollama_first_dispatch_picks_up_a_new_request_trigger_without_a_replacer() {
    let server = serve(vec![reply(r#""Synthetic response.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    install_request_trigger(&mut harness);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["messages"][0]["content"], "Synthetic main. [request]");
}

#[tokio::test]
async fn ollama_charset_retry_picks_up_a_new_request_trigger_without_a_replacer() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![
        gated(&release, reply(r#""첫 번째""#, None)),
        reply(r#""두 번째""#, None),
        reply(r#""Accepted.""#, None),
    ]).await;
    let mut harness = setup(&server.origin, json!({"banCharacterset":["Hang"],"requestRetrys":0}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    install_request_trigger(&mut harness);
    // A module enabled between the attempts takes part from the next send.
    let module = json!([{"id":"late","trigger":[{"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"module","valueType":"value","indent":0}]}]}]);
    harness.commit(WorkingSetCommit { root_mutations: Some(vec![RootMutation::Set { key: "modules".into(), value: module },
        RootMutation::Set { key: "enabledModules".into(), value: json!(["late"]) }]), ..Default::default() });
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_output_row(&harness, &ticket, &execution, "Accepted.");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["messages"][0]["content"], format!("Synthetic main.{}", " [request]".repeat(index)));
    }
}

#[tokio::test]
async fn openai_first_dispatch_picks_up_a_new_request_trigger_without_a_replacer() {
    let server = serve(vec![Reply::Respond { status: "200 OK", body: super::openai_transport::tests::completion() }]).await;
    let mut harness = setup_database(openai_retry_database(&server.origin));
    let ready = harness.ready().await;
    install_request_trigger(&mut harness);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["messages"][0]["content"], format!("{OPENAI_RETRY_SYSTEM} [request]"));
}

#[tokio::test]
async fn openai_retry_picks_up_a_new_request_trigger_without_a_replacer() {
    use super::inputs::SendMode;
    let continuing = SendMode::Continue { used_continue_tokens: 0 };
    for (mode, installed) in [(SendMode::Ordinary, false), (continuing, false), (continuing, true)] {
        check_openai_retry_trigger(mode, installed).await;
    }
}

async fn check_openai_retry_trigger(mode: super::inputs::SendMode, installed: bool) {
    let release = Arc::new(Notify::new());
    let retry = || Reply::Respond { status: "503 Service Unavailable", body: br#"{"error":{"message":"retry"}}"#.to_vec() };
    let server = serve(vec![gated(&release, retry()), retry(),
        Reply::Respond { status: "200 OK", body: super::openai_transport::tests::completion() }]).await;
    let mut harness = setup_database(openai_retry_database(&server.origin));
    harness.intent.mode = mode;
    if installed { install_request_trigger(&mut harness); }
    let ready = harness.ready().await;
    let task = harness.execute(ready);
    server.seen().await;
    if !installed { install_request_trigger(&mut harness); }
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["messages"][0]["content"], format!("{OPENAI_RETRY_SYSTEM}{}", " [request]".repeat(index + usize::from(installed))),
            "{mode:?} installed={installed} attempt={index}");
    }
}

#[tokio::test]
async fn ollama_fallback_reads_the_request_trigger_at_the_model_switch() {
    for activate in [false, true] {
        let release = Arc::new(Notify::new());
        let rejected = Reply::Respond { status: "503 Service Unavailable", body: br#"{"error":{"message":"retry"}}"#.to_vec() };
        let server = serve(vec![gated(&release, rejected), reply(r#""Accepted.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"requestRetrys":0,"openAIKey":"synthetic-key"},
            "preset":{"fallbackModels":{"model":["gpt4o","ollama-hosted"]}}
        }));
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if activate { install_request_trigger(&mut harness); }
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(body["messages"][0]["content"], if activate { "Synthetic main. [request]" } else { "Synthetic main." });
        assert_output_row(&harness, &ticket, &execution, "Accepted.");
    }
}

#[tokio::test]
async fn charset_banned_echo_waits_for_stop_without_redispatch() {
    let server = serve(vec![]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "preset":{"aiModel":"echo_model"},
        "root":{"echoMessage":"안녕","echoDelay":0,"banCharacterset":["Hangul"]}
    }));
    let original = harness.messages();
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    // Observe dispatch after variables. A retry must wake the test even if it keeps the runtime busy.
    let (issued, dispatch) = oneshot::channel();
    let (reissued, retry) = oneshot::channel();
    harness.faults(vec![None, Some(Fault::After(Box::new(move |_| { let _ = issued.send(()); }))),
        Some(Fault::After(Box::new(move |_| { let _ = reissued.send(()); })))]);
    tokio::time::pause();
    let mut task = harness.execute(ready);
    tokio::select! {
        claimed = dispatch => claimed.unwrap(),
        ended = &mut task => panic!("Echo ended before dispatch: {ended:?}"),
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), retry).await;
    tokio::time::resume();

    let first = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!(first.dispatch_attempts, 1);
    assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!((stored.dispatch_id, stored.dispatch_attempts), (first.dispatch_id, 1));
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), original);
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn charset_stop_after_ollama_rejection_ends_without_output() {
    let server = serve(vec![reply(r#""첫 번째""#, None), Reply::HoldHeaders]).await;
    let mut harness = setup(&server.origin, json!({"banCharacterset":["Hang"],"requestRetrys":0}), None);
    let before = harness.messages();
    let since = now_millis();
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let mut task = harness.execute(ready);
    while server.requests().len() < 2 {
        tokio::select! {
            _ = server.seen() => {},
            ended = &mut task => panic!("charset Stop expected the next request, got {ended:?}"),
        }
    }
    let retry = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!(retry.dispatch_attempts, 2);
    assert_eq!(harness.messages(), before);
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!(execution.dispatch_id, retry.dispatch_id);
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
    assert_send_effects(&harness, since);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in requests { assert_eq!(request.body, ORACLE_REQUEST.as_bytes()); }
}

#[tokio::test]
async fn charset_rejections_count_toward_openai_error_retries() {
    let server = serve(vec![
        Reply::Respond { status: "200 OK", body: json!({"choices":[{"message":{"role":"assistant","content":"retry 비용"}}]}).to_string().into_bytes() },
        Reply::Respond { status: "503 Service Unavailable", body: br#"{"error":{"message":"Synthetic unavailable."}}"#.to_vec() },
        Reply::Respond { status: "200 OK", body: super::openai_transport::tests::completion() },
    ]).await;
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    let mut database = buffered_oracle_database(record, record, &server.origin);
    database["requestRetrys"] = json!(1);
    database["banCharacterset"] = json!(["Hang"]);
    let mut harness = setup_database(database);
    let before = harness.messages();
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "charset rejection must consume one error retry");
    for request in requests { assert_eq!(request.body, record["wire"]["body"].as_str().unwrap().as_bytes()); }
    assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 2);
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(execution.diagnostic.unwrap().failure.http_status, Some(503));
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), before);
}

fn openai_replacer_harness(origin: &str, bias: Value) -> Harness {
    use super::cbs::PluginCapture;
    let mut database = openai_retry_database(origin);
    database["banCharacterset"] = json!(["Hang"]);
    database["botPresets"][0]["proxyRequestModel"] = json!("gpt-4o");
    database["botPresets"][0]["bias"] = bias;
    let mut harness = setup_database(database);
    let mut capture = output_host(false);
    capture.plugins = Some(PluginCapture { settled: true, replacer_before_request: 1, replacer_after_request: 1, chat_output: 1, ..Default::default() });
    harness.intent.host = Some(capture);
    harness
}

#[tokio::test]
async fn openai_empty_strong_ban_fails_after_before_request_without_sending() {
    use super::host_port::{HostExchange, HostPort};
    use std::time::Duration;
    let server = serve(vec![]).await;
    let mut harness = openai_replacer_harness(&server.origin, json!([["", -101]]));
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("missing beforeRequest call") };
    let wire = serde_json::to_value(&call).unwrap();
    assert_eq!(wire["call"]["kind"], "replacerBeforeRequest");
    let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true,
        "text": json!({"ok":true,"value":wire["call"]["messages"]}).to_string() })).unwrap();
    port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
    let execution = finish(task).await;
    assert!(server.requests().is_empty());
    assert_eq!(phase(&execution), Phase::Failed);
    let failure = execution.diagnostic.unwrap().failure;
    assert_eq!((failure.category.as_str(), failure.detail.as_deref()), ("invalid", Some("strong-ban-text")));
    assert_eq!(harness.evidence(&ticket).failure, Some(failure));
}

#[tokio::test]
async fn openai_retry_uses_the_previous_replacer_result_after_each_claim() {
    use super::{host_port::{HostExchange, HostPort}, openai_transport::tests::completion};
    use std::time::Duration;

    let retry = || Reply::Respond { status: "503 Service Unavailable", body: br#"{"error":{"message":"retry"}}"#.to_vec() };
    let server = serve(vec![retry(), retry(),
        Reply::Respond { status: "200 OK", body: completion() },
        Reply::Respond { status: "200 OK", body: json!({"choices":[{"message":{"role":"assistant","content":"원문"}}]}).to_string().into_bytes() }]).await;
    let mut harness = openai_replacer_harness(&server.origin, json!([["[[42]]", -7]]));
    let before = harness.messages();
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let first = "First replacement \u{e9b8}.";
    let supplied = [first, first, "Cumulative replacement \u{e9b8}.", "Third replacement."];
    let metadata = json!({"parts":[1, null, {"kind":"image"}]});
    let mut first_dispatch = None;
    for (index, text) in supplied.into_iter().enumerate() {
        let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { panic!("charset retry missing beforeRequest for attempt {}", index + 1); };
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!(wire["call"]["kind"], "replacerBeforeRequest");
        let journal = harness.store.generation_execution(&ticket).unwrap().unwrap();
        assert_eq!(journal.dispatch_attempts, index as u32 + 1);
        assert!(journal.dispatch_id.is_some());
        assert_ne!(journal.dispatch_id, first_dispatch);
        first_dispatch = journal.dispatch_id;
        assert_eq!(server.requests().len(), index);
        let mut prompt = wire["call"]["messages"].clone();
        if index == 0 {
            install_request_trigger(&mut harness);
            prompt[0]["content"] = json!("Plugin system.");
            prompt[0]["pluginMetadata"] = metadata.clone();
        } else {
            assert_eq!(prompt[0]["content"], format!("Plugin system.{}", " [request]".repeat(index)));
            assert_eq!(prompt[0]["pluginMetadata"], metadata);
        }
        let last = prompt.as_array_mut().unwrap().last_mut().unwrap();
        assert_eq!(last["content"], if index == 0 { "Second question." } else { supplied[index - 1] });
        if index == 0 { last["multimodals"] = json!([]); }
        else { assert_eq!(last["multimodals"], json!([])); }
        last["content"] = json!(text);
        // A removed replacer leaves the previous raw result in place on the second attempt.
        let result = if index == 1 { json!({"ok":true}) } else { json!({"ok":true,"value":prompt}) };
        let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true,
            "text": result.to_string() })).unwrap();
        assert!(matches!(port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap(), HostExchange::Idle));

        if index < 2 { continue; } // The HTTP failures have no afterRequest.
        let (raw, edited) = if index == 2 { ("Synthetic reply.", "거절") } else { ("원문", "Edited successful retry.") };
        let after = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = after else { panic!("successful retry did not offer afterRequest"); };
        assert_eq!(serde_json::to_value(&after).unwrap()["call"],
            json!({"kind": "replacerAfterRequest", "mainRequest": true, "mode": "model", "text": raw}));
        assert_eq!(server.requests().len(), index + 1);
        assert_eq!(harness.messages(), before);
        let answer = serde_json::from_value(json!({ "id": id, "index": 0, "last": true,
            "text": json!({"ok":true,"value":edited}).to_string() })).unwrap();
        assert!(matches!(port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap(), HostExchange::Idle));
    }

    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed);
    assert_eq!(harness.messages().len(), before.len() + 1);
    assert_eq!(harness.messages().last().unwrap()["data"], "Edited successful retry.");
    let requests = server.requests();
    assert_eq!(requests.len(), supplied.len());
    for (index, (request, expected)) in requests.iter().zip(supplied).enumerate() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(system.lines().next().unwrap(), format!("Plugin system.{}", " [request]".repeat(index + 1)));
        assert_eq!(body["messages"].as_array().unwrap().last().unwrap()["content"], expected);
        assert_eq!(body["logit_bias"], json!({"42": -7}));
    }
}

#[tokio::test]
async fn perr_failures_keep_only_the_policy_a_fallback_row() {
    let mut cases: Vec<_> = response_cases().into_iter().filter(|case| case.route != "success")
        .map(|case| (case.id.clone(), reply(case.content.get(), None), Some(case))).collect();
    cases.push(("http-500".into(), Reply::Respond { status: "500 Internal Server Error", body: br#"{"error":"Synthetic failure"}"#.to_vec() }, None));
    for (id, response, case) in cases {
        let server = serve(vec![response]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let since = now_millis();
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Failed, "{id}");
        let evidence = harness.evidence(&ticket);
        let expected = match id.as_str() {
            "array-coercion" => failure("type", Some("trim"), Some("output")),
            "array-shadowed-tostring" => failure("type", Some("object-to-primitive"), Some("fallback")),
            "array-marker" => failure("type", Some("substring"), Some("transform")),
            "number-without-thinking" => failure("type", Some("indexOf"), Some("transform")),
            "http-500" => Some(FailureDescriptor { http_status: Some(500), ..failure("http", None, None).unwrap() }),
            other => panic!("unexpected case {other}"),
        };
        assert_eq!(evidence.failure, expected, "{id}");
        assert_eq!(execution.diagnostic.as_ref().map(|value| Some(value.failure.clone())), Some(expected), "{id}");
        if id == "http-500" {
            assert_eq!(execution.diagnostic.as_ref().unwrap().message.as_deref(), Some("Synthetic failure".encode_utf16().collect::<Vec<_>>().as_slice()));
        }
        match case.filter(|case| case.route == "fallback-error") {
            // Ordinary append writes the coerced fallback, then the original failure stands.
            Some(case) => {
                let output: String = serde_json::from_str(case.output.as_ref().unwrap().get()).unwrap();
                assert_output_row(&harness, &ticket, &execution, &output);
                let row = harness.messages().pop().unwrap();
                assert_eq!(row["generationInfo"]["stageTiming"]["stage3"], 0);
                assert_eq!(row["generationInfo"]["stageTiming"]["stage4"], 0);
            },
            None => {
                assert_eq!((harness.messages().len(), execution.output.as_ref(), evidence.output), (3, None, OutputState::None), "{id}");
                assert_eq!(harness.store.generation_status(&ticket).unwrap().checkpoint.0, 0);
            }
        }
        assert_eq!(server.requests().len(), 1);
        assert_send_effects(&harness, since);
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Failed);
        assert_send_effects(&harness, since);
    }
}

#[tokio::test]
async fn buffered_reply_keeps_its_text_when_its_cbs_fails_and_keeps_non_text_policy_a() {
    // The reservation captured no viewport.
    let raw = "{{setvar::mood::lost}}{{screenwidth}}";
    let server = serve(vec![reply(&json!(raw).to_string(), None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"conversation":{"scriptstate":{"$mood":"old"}}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("invalid", Some("cbs-declined:screenwidth"), Some("output")));
    assert_output_row(&harness, &ticket, &execution, raw);
    assert_eq!(harness.conversation()["scriptstate"]["$mood"], "old");
    assert_eq!(server.requests().len(), 1);

    let server = serve(vec![reply(r#"["Hello {{", "char}}."]"#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("type", Some("trim"), Some("output")));
    assert_output_row(&harness, &ticket, &execution, "Hello {{,char}}.");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn canb_cancel_or_preflight_failure_before_the_request_leaves_sends_nothing() {
    // The owned preparation commits the memory marker in its prefix; only an unowned Ready still writes it at the claim.
    for unowned in [false, true] { for cancellation in ["before", "held", "signal-only"] {
        let held_claim = cancellation == "held";
        let server = serve(vec![reply(r#""unused""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let since = now_millis();
        let ready = if unowned { harness.ready_unowned() } else { harness.ready().await };
        let ticket = ready.ticket().clone();
        let execution = if held_claim {
            // The cancel is recorded before the dispatch claim is admitted.
            let (entered, reached) = oneshot::channel();
            let (release, released) = mpsc::channel();
            harness.faults(vec![Some(Fault::Hold { entered, release: released })]);
            let task = harness.execute(ready);
            reached.await.unwrap();
            assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            release.send(()).unwrap();
            finish(task).await
        } else {
            if cancellation == "signal-only" {
                assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
            } else {
                assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            }
            finish(harness.execute(ready)).await
        };
        assert_eq!(phase(&execution), Phase::Cancelled);
        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.cancel_decision), (DispatchState::None, (cancellation != "signal-only").then_some(CancelReason::User)));
        assert!(execution.dispatch_id.is_none());
        assert_eq!((server.requests().len(), harness.messages().len()), (0, 3));
        if cancellation == "signal-only" || !unowned { assert_send_effects(&harness, since); }
        else {
            assert_eq!(harness.store.read_root(None).unwrap().value["statics"], json!({"messages":1,"imports":0}));
            assert!(harness.store.read_character("character", None).unwrap().unwrap().value["lastInteraction"].as_u64().unwrap() >= since);
            assert!(harness.conversation().get("lastMemory").is_none());
        }
    } }
    let server = serve(vec![reply(r#""unused""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let production = OwnerLimits::production();
    let invalid = OwnerLimits { transport: super::ollama_transport::TransportLimits { max_request_bytes: 0, ..production.transport }, ..production };
    let execution = finish(harness.execute_with(ready, invalid)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.dispatch, evidence.failure), (DispatchState::None, failure("limit", Some("invalid-transport-limits"), Some("preflight"))));
    assert_eq!(server.requests().len(), 0);
    assert_eq!(harness.conversation()["lastMemory"], "NewChat");
    // The transport's URL rules run before the claim; userinfo would otherwise reach this server.
    for (scheme, detail) in [("ftp://", "invalid-host"), ("http://user@", "userinfo")] {
        let server = serve(vec![reply(r#""unused""#, None)]).await;
        let host = format!("{scheme}{}", server.origin.trim_start_matches("http://"));
        let mut harness = setup(&host, json!({}), None);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Failed, "{detail}");
        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.failure), (DispatchState::None, failure("type", Some(detail), Some("preflight"))));
        assert_eq!(String::from_utf16_lossy(execution.diagnostic.unwrap().message.as_deref().unwrap()), "Invalid URL");
        assert!(execution.dispatch_id.is_none());
        assert_eq!(server.requests().len(), 0);
        assert_eq!(harness.conversation()["lastMemory"], "NewChat");
    }
}

#[derive(Debug, Clone, Copy)]
enum Cana { Headers, Body, BeforeAdmission, AfterAdmission }

#[tokio::test]
async fn cana_cancel_after_the_request_linearizes_at_output_segment_admission() {
    for mode in [Cana::Headers, Cana::Body, Cana::BeforeAdmission, Cana::AfterAdmission] {
        let response = match mode {
            Cana::Headers => Reply::HoldHeaders,
            Cana::Body => Reply::HoldBody(br#"{"message":{"content":"partial"#.to_vec()),
            Cana::BeforeAdmission | Cana::AfterAdmission => reply(r#""Committed before cancel.""#, None),
        };
        let server = serve(vec![response]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("before", "after")]}}));
        let since = now_millis();
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let (entered, reached) = oneshot::channel();
        let (release, released) = mpsc::channel();
        match mode {
            Cana::BeforeAdmission => harness.output_faults(vec![None, Some(Fault::Hold { entered, release: released })]),
            Cana::AfterAdmission => harness.output_faults(vec![None, Some(Fault::Admitted(entered))]),
            _ => drop(entered),
        }
        let task = harness.execute(ready);
        match mode {
            Cana::Headers | Cana::Body => server.seen().await,
            _ => reached.await.unwrap(),
        }
        // After admission this waits for the output segment to finish under the ticket gate.
        assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running, "{mode:?}");
        let _ = release.send(());
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{mode:?}");
        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.cancel_decision), (DispatchState::Issued, Some(CancelReason::User)), "{mode:?}");
        assert_eq!(server.requests().len(), 1);
        if matches!(mode, Cana::AfterAdmission) {
            assert_output_row(&harness, &ticket, &execution, "Committed after cancel.");
        } else {
            assert_eq!((harness.messages().len(), execution.output.is_none(), evidence.output), (3, true, OutputState::None), "{mode:?}");
        }
        assert_send_effects(&harness, since);
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Cancelled);
        assert_send_effects(&harness, since);
    }
}

#[tokio::test]
async fn lost_output_reply_after_the_library_commit_resolves_once_without_retry() {
    // Lost reply resolved by the owner, resolution unavailable with and without a count, terminal persistence unavailable.
    for (minimum, faults) in [
        (0, vec![None, Some(Fault::LoseReply)]),
        (0, vec![None, Some(Fault::LoseReply), Some(Fault::Unavailable)]),
        (100, vec![None, Some(Fault::LoseReply), Some(Fault::Unavailable)]),
        (0, vec![None, None, Some(Fault::Unavailable)]),
    ] {
        let deferred = faults.len() == 3;
        let expected = if minimum > 0 { Phase::Failed } else { Phase::Completed };
        let server = serve(vec![reply(r#""{{addvar::counter::1}}Committed once.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"autoContinueMinTokens":minimum},
            "character":{"customscript":[output_rule("once", "ONCE")]},
            "conversation":{"scriptstate":{"$counter":"0"}}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        harness.output_faults(faults);
        let execution = finish(harness.execute(ready)).await;
        if deferred {
            assert!(execution.result.is_err());
            if minimum > 0 { assert!(is_code(&execution.result, "output-unresolved")); }
            assert_eq!(harness.store.generation_status(&ticket).unwrap().phase, Phase::Running);
            // The recovery obligation stays in the registry and settles without another request.
            let resolved = service::resolve_owner(&mut harness.store, &ticket).unwrap();
            assert_eq!(resolved.phase, expected, "minimum {minimum}");
            assert_eq!(resolved.follow_up, None);
            if minimum > 0 {
                assert_eq!(harness.evidence(&ticket).failure, failure("consumer", Some("delivery-unknown"), Some("offer")));
            }
        } else {
            assert_eq!(phase(&execution), Phase::Completed);
        }
        assert_eq!(harness.messages().len(), 4);
        let OutputState::Committed(receipt) = harness.evidence(&ticket).output else { panic!("output receipt") };
        assert_eq!(harness.store.generation_status(&ticket).unwrap().committed_revision, Some(receipt.receipt_revision));
        assert_eq!(harness.messages()[3]["data"], "Committed ONCE.");
        assert_eq!(receipt.output_hash, risunest_sync_wire::hash(b"Committed ONCE."));
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        let recovered = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(recovered.phase, expected, "minimum {minimum}");
        assert_eq!(recovered.follow_up, None);
        assert_eq!(reopened.revision().unwrap(), receipt.receipt_revision);
        let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!(conversation["scriptstate"]["$counter"], "1");
        assert_eq!(conversation["message"], json!(harness.messages()));
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn reroll_output_trigger_resends_once_then_continues_only_the_second_reply() {
    use super::{inputs::SendMode, operation::FollowUp};
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for state in ["generating", "prepared"] {
        let original = json!({"role":"char","data":"Original.","chatId":"original"});
        let mut prefix = vec![json!({"role":"user","data":"Question.","chatId":"anchor"})];
        if state == "prepared" { prefix.push(original.clone()); }
        let recovery = json!({"attemptId":"synthetic-reroll","phase":state,"startIndex":1,"anchorId":"anchor",
            "original":[original],"responseCount":1,"outputs":{}});
        let server = serve(vec![reply(r#""First.""#, None), reply(r#""Second""#, None), reply(r#"" ends.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"autoContinueChat":true},"messages":prefix,
            "conversation":{"rerollRecovery":recovery,"scriptstate":{"$again":"1"}},
            "character":{"lowLevelAccess":true,"triggerscript":[{"type":"output","comment":"",
                "conditions":[],"effect":[
                    {"type":"v2If","source":"again","condition":"=","target":"1","targetType":"value","indent":0},
                    {"type":"v2SetVar","var":"again","operator":"=","valueType":"value","value":"0","indent":1},
                    {"type":"v2SendAIprompt","indent":1},
                    {"type":"v2EndIndent","indent":0}
                ]}]}
        }));
        let mut parent = None;
        let mut leaf = None;
        for round in 0..3 {
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            let (ticket, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref())
                .unwrap_or_else(|error| panic!("{state} round {round}: {error:?}"));
            if state == "generating" { harness.store.generation_bind_reroll(&ticket, "live").unwrap(); }
            let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
            let execution = finish(harness.execute(ready)).await;
            assert_eq!(phase(&execution), Phase::Completed, "{state} round {round}: {execution:?}");
            let terminal = harness.store.generation_execution(&ticket).unwrap().unwrap().terminal;
            assert!(matches!(terminal, Some(generation::TerminalDecision::Normal { resend_chat, .. }) if resend_chat == (round == 0)),
                "{state} round {round}: {terminal:?}");
            match (round, execution.result.unwrap().follow_up) {
                (1, Some(FollowUp::Continue { used_continue_tokens, unfinished: true })) => {
                    harness.intent.mode = SendMode::Continue { used_continue_tokens };
                    parent = Some(ticket);
                }
                (0, None) => {}
                (2, None) => leaf = Some(ticket),
                other => panic!("{state}: unexpected follow-up {other:?}"),
            }
        }
        assert_eq!(server.requests().len(), 3);
        let reopened = harness.store.open_native_job_store().unwrap();
        let saved = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let rows = saved["message"].as_array().unwrap();
        assert_eq!(&rows[..prefix.len()], prefix.as_slice());
        let generated = &rows[prefix.len()..];
        assert_eq!(generated.iter().map(|row| row["data"].as_str().unwrap()).collect::<Vec<_>>(), ["First.", "Second ends."]);
        let mut expected = recovery;
        if state == "generating" {
            expected["firstOutput"] = json!({"id":generated[0]["chatId"],"offset":0});
            for row in generated { expected["outputs"][row["chatId"].as_str().unwrap()] = row.clone(); }
        }
        assert_eq!(saved["rerollRecovery"], expected, "{state}");
        if state == "generating" {
            // A separate writer moved both paid replies without updating the recovery position.
            let inserted = json!({"role":"user","data":"Independent edit.","chatId":"inserted"});
            harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange {
                character_id: "character".into(), conversation_id: "conversation".into(),
                start: 1, delete_count: 0, messages: vec![inserted.clone()], conversation: None, configured_index: None, patch: None,
            }]), ..Default::default() });
            let ticket = leaf.unwrap();
            let revision = harness.store.revision().unwrap();
            let result = harness.store.generation_finish_reroll(&ticket, generation::RerollAction::Recover, "reopened").unwrap();
            assert!(matches!(&result, generation::RerollDisposition::Retained(proof) if proof.revision == revision + 1));
            let mut reader = harness.store.open_native_job_store().unwrap();
            assert_eq!(reader.generation_finish_reroll(&ticket, generation::RerollAction::Recover, "reopened").unwrap(), result);
            assert_eq!(reader.revision().unwrap(), revision + 1);
            let retained = reader.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            assert_eq!(retained["message"], json!([prefix[0], inserted, generated[0], generated[1]]));
            // Recovery restores the original at firstOutput and removes only rows still listed in outputs.
            expected["startIndex"] = json!(2);
            expected["outputs"] = json!({});
            assert_eq!(retained["rerollRecovery"], expected);
            assert_eq!(server.requests().len(), 3);
        }
    }
}

#[tokio::test]
async fn buffered_windowed_reroll_tracks_the_exact_reply_with_a_lost_output_ack() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-reroll.json")).unwrap();
    let rows = fixture["messages"].as_array().unwrap();
    let start = rows.iter().position(|row| row["chatId"] == "reroll-original").unwrap();
    let reset = rows.iter().position(|row| row["disabled"] == "allBefore").unwrap();
    assert!(reset > 0 && start > 8);
    let history = &rows[..start];
    let original = &rows[start..];
    let recovery = json!({"attemptId": "synthetic-lost-reroll", "phase": "generating",
        "startIndex": start, "anchorId": history.last().unwrap()["chatId"],
        "original": original, "responseCount": 1, "outputs": {}});
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(&fixture["reply"].to_string(), None))]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "messages": history, "conversation": {"rerollRecovery": recovery},
        "character":{"triggerscript":[{"comment":"","type":"manual","conditions":[],"effect":[
            {"type":"triggerlua","code":r#"function onOutput(id)
                local index = getChatLength(id) - 1
                local reply = getChatData(id, index)
                setChatVar(id, "rerollOutputIndex", tostring(index))
                setChatVar(id, "rerollOutputText", reply)
                setChat(id, index - 1, "Earlier row changed by onOutput.")
                setChat(id, -1, "Lua changed " .. reply)
            end"#}
        ]}]}
    }));
    harness.intent.history_window = Some(super::inputs::HistoryWindowRequest { multiplier: 2.0 });
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    // Lose the final write after the parsed reply was acknowledged and onOutput edited it.
    harness.output_faults(vec![None, None, Some(Fault::LoseReply), Some(Fault::Unavailable)]);
    let task = harness.execute(ready);
    server.seen().await;
    assert_eq!(harness.messages(), history);
    assert_eq!(harness.conversation()["rerollRecovery"], recovery);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/api/chat"));
    let request: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(request["stream"], false);
    let sent_turns: Vec<_> = request["messages"].as_array().unwrap().iter()
        .filter(|row| row["role"] != "system").cloned().collect();
    let visible_turns: Vec<_> = history[reset + 1..].iter().map(|row| json!({
        "role": if row["role"] == "char" { "assistant" } else { "user" }, "content": row["data"],
    })).collect();
    assert_eq!(sent_turns, visible_turns);

    let revision = harness.store.revision().unwrap();
    release.notify_one();
    assert!(finish(task).await.result.is_err());
    let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
    let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
    assert_eq!((status.phase.clone(), status.pending_commit), (Phase::Completed, false));
    assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap(), status);
    let OutputState::Committed(receipt) = service::owner_status(&reopened, &ticket).unwrap().output else { panic!("output receipt") };
    assert_eq!(status.committed_revision, Some(receipt.receipt_revision));
    assert_eq!((receipt.source_sequence, receipt.receipt_revision), (2, revision + 2));
    assert_eq!(reopened.revision().unwrap(), revision + 2);
    let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let (output, earlier) = conversation["message"].as_array().unwrap().split_last().unwrap();
    let mut expected_history = history.to_vec();
    expected_history.last_mut().unwrap()["data"] = json!("Earlier row changed by onOutput.");
    assert_eq!(earlier, expected_history);
    assert_eq!(output["role"], "char");
    assert_eq!(output["data"], format!("Lua changed {}", fixture["reply"].as_str().unwrap()));
    assert_eq!(receipt.output_hash, risunest_sync_wire::hash(output["data"].as_str().unwrap().as_bytes()));
    assert_eq!(output["chatId"], status.message_id);
    assert_eq!(output["generationInfo"]["generationId"], status.message_id);
    assert_eq!(conversation["scriptstate"]["$rerollOutputIndex"], start.to_string());
    assert_eq!(conversation["scriptstate"]["$rerollOutputText"], fixture["reply"]);
    let mut tracked = recovery;
    tracked["firstOutput"] = json!({"id": status.message_id, "offset": 0});
    tracked["outputs"][status.message_id.as_str()] = output.clone();
    assert_eq!(conversation["rerollRecovery"], tracked);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn dup_duplicate_execute_dropped_ready_and_unpolled_execute_issue_at_most_one_request() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""Only once.""#, None))]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    assert!(matches!(harness.prepare(&ticket).await.unwrap(),
        ReadyPreparation::Existing(status) if status.phase == Phase::Running));
    release.notify_one();
    assert_eq!(phase(&finish(task).await), Phase::Completed);
    assert!(matches!(harness.prepare(&ticket).await.unwrap(),
        ReadyPreparation::Existing(status) if status.phase == Phase::Completed));
    assert_eq!(server.requests().len(), 1);

    let server = serve(Vec::new()).await;
    let messages = text_fixture()["effectMessages"].clone();
    let mut harness = setup(&server.origin, json!({}), Some(messages));
    for unpolled in [false, true] {
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let normalized = harness.messages();
        assert!(normalized.iter().all(|row| !row["chatId"].is_null()), "ID effects precede Ready");
        if unpolled { drop(owner::execute_ready_ollama(ready, harness.access.clone(), OwnerLimits::production())); } else { drop(ready); }
        assert_eq!(service::owner_status(&harness.store, &ticket).unwrap().status.phase, Phase::Running);
        // The next reservation's bounded pass settles the abandoned owner, or an explicit resolve does.
        let status = if unpolled { harness.reserve(); harness.store.generation_status(&ticket).unwrap() }
            else { service::resolve_owner(&mut harness.store, &ticket).unwrap() };
        assert_eq!(status.phase, Phase::Cancelled);
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.messages(), normalized);
    }
    assert_eq!(server.requests().len(), 0);
}

const RESTART_TEST: &str = "RISUNEST_NATIVE_OWNER_RESTART_TEST";
const RESTART_ROOT: &str = "RISUNEST_NATIVE_OWNER_RESTART_ROOT";
const RESTART_TICKET: &str = "RISUNEST_NATIVE_OWNER_RESTART_TICKET";

fn recover_interrupted_child(test: &str) -> bool {
    if std::env::var(RESTART_TEST).ok().as_deref() != Some(test) { return false; }
    let root = std::path::PathBuf::from(std::env::var_os(RESTART_ROOT).expect("child store path"));
    let ticket: Ticket = serde_json::from_str(&std::env::var(RESTART_TICKET).unwrap()).unwrap();
    let mut store = PersistentStore::open(&root).unwrap();
    assert_eq!(service::resolve_owner(&mut store, &ticket).unwrap().phase, Phase::Interrupted);
    true
}

async fn interrupt_and_restart(module: &str, test: &str, harness: &Harness, ticket: &Ticket, task: tokio::task::JoinHandle<OwnerExecution>) {
    // The process loses its owner after the request left; dropping it performs no store work.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let module = module.split_once("::").unwrap().1;
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(RESTART_TEST, test).env(RESTART_ROOT, harness.directory.path()).env(RESTART_TICKET, serde_json::to_string(ticket).unwrap())
        .status().expect("start isolated Rust test process");
    assert!(status.success(), "restarted process failed: {status}");
    let evidence = harness.evidence(ticket);
    assert_eq!((evidence.status.phase.clone(), evidence.dispatch), (Phase::Interrupted, DispatchState::Uncertain));
}

#[tokio::test]
async fn dup_restart_after_issued_interrupts_without_another_request() {
    let test = "dup_restart_after_issued_interrupts_without_another_request";
    if recover_interrupted_child(test) { return; }
    let server = serve(vec![Reply::HoldHeaders]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    interrupt_and_restart(module_path!(), test, &harness, &ticket, task).await;
    assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Interrupted);
    assert_eq!((server.requests().len(), harness.messages().len()), (1, 3));
}

#[tokio::test]
async fn a_reply_follows_a_foreign_message_and_variable_edit() {
    for message_edit in [true, false] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""Reply after edits.""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("after", "AFTER")]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let variables = json!({"newer": "variable"});
        let mut commit = WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: variables.clone() }]), ..Default::default() };
        if message_edit {
            let mut message = harness.messages()[0].clone();
            message["data"] = json!("Edited during the wait.");
            commit.conversations = Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
                start: 0, delete_count: 1, messages: vec![message], conversation: None, configured_index: None, patch: None }]);
        }
        harness.commit(commit);
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(harness.conversation()["scriptstate"], variables);
        assert_eq!(phase(&execution), Phase::Completed);
        assert_output_row(&harness, &ticket, &execution, "Reply AFTER edits.");
        assert_eq!(harness.messages()[0]["data"] == "Edited during the wait.", message_edit);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn a_message_added_while_a_reply_streams_follows_it() {
    let gates: Vec<Arc<Notify>> = (0..2).map(|_| Arc::default()).collect();
    let server = serve(vec![Reply::Stream([("First", false), (" and last.", true)].iter().zip(&gates).map(|((content, done), gate)|
        (stream_line(&json!({"message":{"content":content},"done":done})), Some(gate.clone()))).collect())]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},
        "character":{"customscript":[output_rule("last", "LAST")]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let add = |harness: &mut Harness, id: &str| {
        let start = harness.messages().len() as i64;
        let added = json!({"role":"user","chatId":id,"data":"Added by a script."});
        harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(),
            conversation_id: "conversation".into(), start, delete_count: 0, messages: vec![added.clone()],
            conversation: None, configured_index: None, patch: None }]), ..Default::default() });
        added
    };
    let awaited = add(&mut harness, "awaited");
    gates[0].notify_one();
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    wait_for_live_text(&live, |text| text == "First").await;
    let streamed = add(&mut harness, "streamed");
    let before = harness.messages();
    gates[1].notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let rows = harness.messages();
    let (last, reply) = (rows.len() - 1, rows.len() - 2);
    assert_eq!((rows.len(), &rows[..reply], &rows[last]), (before.len() + 1, &before[..reply], &streamed));
    assert_eq!((&rows[reply - 1], &rows[reply]["data"]), (&awaited, &json!("First and LAST.")));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_reply_without_a_place_ends_stale_and_leaves_what_the_other_writer_stored() {
    let question = json!({"role":"user","chatId":"question","data":"Synthetic question."});
    let continued = json!({"role":"char","chatId":"continued","data":"Start."});
    for (change, continues, streams) in [("chat", false, false), ("chat", false, true), ("character", false, false), ("character", false, true),
        ("continued row", true, false), ("continued row", true, true), ("continued text", true, true)] {
        let case = format!("{change}, streams {streams}");
        let gates: Vec<Arc<Notify>> = (0..2).map(|_| Arc::default()).collect();
        let server = serve(vec![if streams {
            Reply::Stream([(" First", false), (" and last.", true)].iter().zip(&gates).map(|((content, done), gate)|
                (stream_line(&json!({"message":{"content":content},"done":done})), Some(gate.clone()))).collect())
        } else { gated(&gates[1], reply(r#"" First and last.""#, None)) }]).await;
        let messages = if continues { json!([question, continued]) } else { json!([question]) };
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":streams}, "messages":messages}));
        if continues { harness.intent.mode = super::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if streams {
            gates[0].notify_one();
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            wait_for_live_text(&live, |text| text.ends_with("First")).await;
        }
        let edited = json!({"role":"char","chatId":"continued","data":"Edited."});
        let range = |messages| ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
            start: 1, delete_count: 1, messages, conversation: None, configured_index: None, patch: None };
        harness.commit(match change {
            "character" => WorkingSetCommit { delete_character_ids: Some(vec!["character".into()]), ..Default::default() },
            _ => WorkingSetCommit { conversations: Some(vec![match change {
                "chat" => ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() },
                "continued row" => range(Vec::new()),
                _ => range(vec![edited.clone()]),
            }]), ..Default::default() },
        });
        let revision = harness.store.revision().unwrap();
        gates[1].notify_one();
        let execution = finish(task).await;
        assert_eq!((phase(&execution), execution.output.is_none()), (Phase::Stale, true), "{case}: {:?}", execution.diagnostic);
        assert_eq!((harness.evidence(&ticket).output, harness.store.revision().unwrap()), (OutputState::None, revision), "{case}");
        let left = harness.store.read_conversation("character", "conversation", None).unwrap().map(|chat| chat.value["message"].clone());
        assert_eq!(left, match change {
            "continued row" => Some(json!([question])),
            "continued text" => Some(json!([question, edited])),
            _ => None,
        }, "{case}");
        assert_eq!(harness.store.read_character("character", None).unwrap().is_some(), change != "character", "{case}");
        assert_eq!(server.requests().len(), 1, "{case}");
    }
}

#[tokio::test]
async fn binding_change_during_the_operation_ends_stale() {
    for start in [SyncTarget::None, SyncTarget::Server("synthetic-server".into()), SyncTarget::External("synthetic-external".into())] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""Reply after binding change.""#, None))]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        if start != SyncTarget::None { bind(&mut harness.store, start.clone()); }
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        switch_binding(&mut harness.store);
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!((phase(&execution), execution.diagnostic.is_none()), (Phase::Stale, true), "{start:?}");
        assert_eq!((harness.messages().len(), execution.output.is_none()), (3, true));
        assert_eq!(harness.evidence(&ticket).output, OutputState::None);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn sync_bound_send_completes_and_queues_its_units_for_the_binding() {
    for target in [SyncTarget::Server("synthetic-server".into()), SyncTarget::External("synthetic-external".into())] {
        let server = serve(vec![reply(r#""Bound reply.""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        bind(&mut harness.store, target.clone());
        let authority = harness.store.lww_binding_authority().unwrap();
        assert!(harness.store.lww_read_outbox(authority, 1000).unwrap().entries.is_empty());
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        harness.intent.target.binding_authority = authority;
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).expect("a sync-bound device reserves a native send");
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{target:?}");
        assert_output_row(&harness, &ticket, &execution, "Bound reply.");
        // A push read under the binding's authority, which a run still protecting its conversation would withhold from.
        let queued = harness.store.lww_read_outbox_generating(authority, 1000, &[]).unwrap().entries;
        let keys = queued.into_iter().map(|entry| entry.key).collect::<Vec<_>>();
        assert!(keys.contains(&UnitKey::new(&["messages", "character", "conversation"]).unwrap()), "{target:?} {keys:?}");
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn ordinary_ollama_send_keeps_its_reserved_delivery_and_history_rewrite() {
    use super::inputs::HistoryWindowRequest;

    for (streaming, windowed) in [(true, false), (true, true), (false, false), (false, true)] {
        let release = Arc::new(Notify::new());
        let response = if streaming {
            Reply::Stream(vec![(stream_line(&json!({"message":{"content":"Synthetic response."},"done":true})), None)])
        } else {
            reply(r#""Synthetic response.""#, None)
        };
        let server = serve(vec![gated(&release, response)]).await;
        let mut messages = text_fixture()["messages"].clone();
        if windowed { messages[1]["disabled"] = json!("allBefore"); }
        messages[2]["data"] = json!("{{addvar::n::1}}Question {{getvar::n}}.");
        let use_streaming = if streaming && windowed { json!("enabled") } else { json!(streaming) };
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"useStreaming":use_streaming},
            "conversation":{"scriptstate":{"$n":"2","preserve":"value"}},
            "messages":messages
        }));
        harness.intent.history_window = windowed.then_some(HistoryWindowRequest { multiplier: 1.0 });
        let before = harness.messages();
        let ticket = harness.reserve();
        assert!(server.requests().is_empty());
        assert_eq!(harness.messages(), before);
        harness.commit(WorkingSetCommit { root_mutations: Some(vec![
            RootMutation::Set { key: "useStreaming".into(), value: json!(!streaming) }
        ]), ..Default::default() });
        let before_preparation = harness.store.revision().unwrap();
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let task = harness.execute(ready);
        server.seen().await;

        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.output), (DispatchState::Issued, OutputState::None));
        let revision = harness.store.revision().unwrap();
        let receipts = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap().receipts;
        assert_eq!(receipts.iter().map(|receipt| receipt.revision).collect::<Vec<_>>(), [before_preparation + 1, before_preparation + 2]);
        assert_eq!(revision, before_preparation + 2);
        let mut rewritten = before;
        rewritten[2]["data"] = json!("Question 3.");
        assert_eq!(harness.messages(), rewritten);
        assert_eq!(harness.conversation()["scriptstate"], json!({"$n":"3","preserve":"value"}));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(request["stream"], streaming);
        let sent = request["messages"].as_array().unwrap();
        assert!(sent.iter().any(|message| message["content"] == "Question 3."));
        assert_eq!(sent.iter().any(|message| message["content"] == "First question."), !windowed);
        assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status) if status.phase == Phase::Running));

        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, "Synthetic response.");
        assert_eq!(harness.store.revision().unwrap(), revision + 1);
        assert_eq!(&harness.messages()[..rewritten.len()], rewritten.as_slice());
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn editprocess_inject_persists_before_strip_and_reads_edited_history() {
    for (windowed, filtered) in [(false, false), (true, true), (false, true)] {
        let server = serve(vec![reply(r#""Synthetic response.""#, None)]).await;
        let mut messages = if filtered {
            vec![
                json!({"role":"user","data":"WRITE:hidden","chatId":"hidden"}),
                json!({"role":"char","data":"WRITE:reset","chatId":"reset","disabled":"allBefore"}),
                json!({"role":"user","data":"WRITE:disabled","chatId":"disabled","disabled":true}),
            ]
        } else { Vec::new() };
        let first = messages.len();
        messages.extend([
            json!({"role":"user","data":"WRITE:first","chatId":"first","futureMessage":{"preserve":true}}),
            json!({"role":"char","data":"READ","chatId":"second"}),
        ]);
        let inject = if windowed {
            json!({"type":"editprocess","in":"STORED:","out":"unused","flag":"g<inject>","ableFlag":true})
        } else { json!({"type":"editprocess","in":"STORED:","out":"@@inject"}) };
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"modules":[{"id":"selected","regex":[inject,
                {"type":"editprocess","in":"READ","out":"seen={{previoususerchat}}"}]}],"enabledModules":["selected"]},
            "character":{"customscript":[{"type":"editprocess","in":"WRITE:","out":"STORED:"}],
                "triggerscript":[{"type":"start","comment":"","conditions":[],"effect":[
                    {"type":"impersonate","role":"user","value":"WRITE:tail"}]}]},
            "messages":messages
        }));
        harness.intent.history_window = windowed.then_some(super::inputs::HistoryWindowRequest { multiplier: 1.0 });
        let mut expected = harness.messages();
        let ticket = harness.reserve();
        assert_eq!(harness.messages(), expected);
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        expected[first]["data"] = json!("STORED:first");
        let saved = harness.messages();
        assert_eq!(&saved[..expected.len()], expected.as_slice(), "injected history before stripping, windowed={windowed}, filtered={filtered}");
        assert_eq!(saved.len(), expected.len() + 2);
        assert_eq!(saved[expected.len()]["data"], "STORED:tail", "injection into the row appended at start");
        assert_eq!(saved.last().unwrap()["data"], "Synthetic response.");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let turns = request["messages"].as_array().unwrap().iter().filter(|row| row["role"] != "system")
            .map(|row| row["content"].as_str().unwrap()).collect::<Vec<_>>();
        // Full history passes the selected ordinal to CBS, even when inject writes a later stored row.
        let seen = if filtered && !windowed { "seen=WRITE:hidden" } else { "seen=STORED:first" };
        let mut sent = vec!["first", seen, "tail"];
        if !filtered { sent.insert(0, "Synthetic greeting."); }
        assert_eq!(turns, sent, "windowed={windowed}, filtered={filtered}");
    }
}

#[tokio::test]
async fn editprocess_inject_keeps_the_reached_writes_when_a_later_rule_fails() {
    let reason = "limit:text-units";
    // A text of 256 MB is past what a parse may build.
    let failing = format!("{{{{replace::{0}::a::{0}}}}}", "a".repeat(16_000));
    let server = serve(Vec::new()).await;
    let text = "a".repeat(40);
    let mut harness = output_harness(&server.origin, &json!({
        "character":{"customscript":[
            {"type":"editprocess","in":"WRITE:","out":"STORED:"},
            {"type":"editprocess","in":"STORED:","out":"@@inject"},
            {"type":"editprocess","in":"^a+$","out":failing}],
            "triggerscript":[{"type":"start","comment":"","conditions":[],"effect":[
                {"type":"impersonate","role":"user","value":"WRITE:tail"}]}]},
        "messages":[{"role":"user","chatId":"first","data":"WRITE:first"},
            {"role":"char","chatId":"failed","data":format!("WRITE:{text}")}]
    }));
    let mut expected = harness.messages();
    let ticket = harness.reserve();
    let ReadyPreparation::Failed { error, status } = harness.prepare(&ticket).await.unwrap() else { panic!("expected {reason}") };
    assert_eq!(error, PreparationError::Invalid(reason.into()));
    assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(error)));
    expected[0]["data"] = json!("STORED:first");
    expected[1]["data"] = json!(format!("STORED:{text}"));
    let saved = harness.messages();
    assert_eq!(saved.len(), expected.len() + 1);
    assert_eq!(&saved[..expected.len()], expected.as_slice(), "injection before {reason} in the same row");
    assert_eq!(saved.last().unwrap()["data"], "WRITE:tail");
    assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status) if status.phase == Phase::Failed));
    assert_eq!(harness.messages(), saved);
    assert!(server.requests().is_empty());
}

fn is_code<T>(result: &StoreResult<T>, code: &str) -> bool {
    matches!(result, Err(StoreError::Validation { message }) if message == &format!("native-generation:{code}"))
}

fn edit_first_message(store: &mut PersistentStore, data: &str) {
    let conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let mut message = conversation["message"][0].clone();
    message["data"] = json!(data);
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::ReplaceRange {
        character_id: "character".into(), conversation_id: "conversation".into(), start: 0, delete_count: 1, messages: vec![message],
        conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
}

#[tokio::test]
async fn a_target_edit_racing_the_output_commit_stays_before_the_reply() {
    let server = serve(vec![reply(r#""Raced reply.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let mut racer = harness.store.open_native_job_store().unwrap();
    harness.output_faults(vec![None, Some(Fault::Race(Box::new(move || edit_first_message(&mut racer, "Edited in the race."))))]);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!((phase(&execution), execution.diagnostic.is_none()), (Phase::Completed, true));
    assert_output_row(&harness, &ticket, &execution, "Raced reply.");
    assert_eq!((harness.messages().len(), harness.messages()[0]["data"].as_str()), (4, Some("Edited in the race.")));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_owner_lost_after_dispatch_is_interrupted_unless_a_caller_cancelled() {
    for cancelled in [false, true] {
        let server = serve(vec![Reply::HoldHeaders]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        // Presence::Abandoned: the caller's signal settles through recovery of the dropped owner.
        let status = if cancelled { service::cancel_generation(&mut harness.store, &ticket).unwrap() }
            else { service::resolve_owner(&mut harness.store, &ticket).unwrap() };
        let evidence = harness.evidence(&ticket);
        if cancelled {
            assert_eq!((status.phase, evidence.dispatch, evidence.cancel_decision), (Phase::Cancelled, DispatchState::Issued, Some(CancelReason::User)));
        } else {
            assert_eq!((status.phase, evidence.dispatch, evidence.cancel_decision), (Phase::Interrupted, DispatchState::Uncertain, None));
        }
        assert_eq!((server.requests().len(), harness.messages().len()), (1, 3));
    }
    // Before any dispatch, a dropped capability cancelled by its caller keeps that reason.
    let server = serve(Vec::new()).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    drop(ready);
    assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Cancelled);
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.dispatch, evidence.cancel_decision), (DispatchState::None, Some(CancelReason::User)));
    assert_eq!(server.requests().len(), 0);
}

#[tokio::test]
async fn settle_lost_applies_the_foreign_recovery_rule_only_for_the_record_owner() {
    let server = serve(Vec::new()).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve();
    let Start::Started { owner, .. } = harness.store.generation_resume_preparation(&ticket).unwrap() else { panic!("not started") };
    harness.store.generation_ensure_history_ids(&owner).unwrap();
    let lifecycle = uuid::Uuid::new_v4().to_string();
    harness.store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    harness.store.generation_send_variables(&owner, &lifecycle, &super::preparation_effects::PreparedVariablePlan::default()).unwrap();
    harness.store.generation_send_memory(&owner, &lifecycle, None).unwrap();
    assert!(matches!(harness.store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    let before = journal(&harness.store);
    let foreign = Owner { token: uuid::Uuid::new_v4().to_string(), ..owner.clone() };
    assert!(is_code(&harness.store.generation_settle_lost(&foreign), "stale-owner"));
    assert_eq!(journal(&harness.store), before);
    assert_eq!(harness.store.generation_settle_lost(&owner).unwrap().phase, Phase::Interrupted);
    assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::Uncertain);
    // The first terminal phase stands.
    assert_eq!(harness.store.generation_settle_lost(&owner).unwrap().phase, Phase::Interrupted);
    assert_eq!(harness.messages().len(), 3);
}

#[tokio::test]
async fn a_full_registry_settles_abandoned_owners_first_and_otherwise_refuses_without_writing() {
    let server = serve(Vec::new()).await;
    let mut harness = setup_many(&server.origin, &["conversation-2", "conversation-3"]);
    // No bounded pass, so only the full pass at the cap can make room.
    let limits = RegistryLimits { capacity: 2, pass: 0 };
    let first = harness.ready_in("conversation", limits).await;
    let second = harness.ready_in("conversation-2", limits).await;
    let ticket = harness.reserve_in("conversation-3");
    let before = journal(&harness.store);
    assert!(is_code(&harness.prepare_limited(&ticket, limits).await.map_err(|error| error.source), "lifecycle-limit"));
    assert_eq!(journal(&harness.store), before);
    assert_eq!(harness.store.generation_status(&ticket).unwrap().phase, Phase::Reserved);
    let abandoned = first.ticket().clone();
    drop(first);
    let third = match harness.prepare_limited(&ticket, limits).await.unwrap() {
        ReadyPreparation::Ready(ready) => ready,
        other => panic!("not ready: {other:?}"),
    };
    assert_eq!(harness.store.generation_status(&abandoned).unwrap().phase, Phase::Cancelled);
    let tickets = [second.ticket().clone(), third.ticket().clone()];
    drop((second, third));
    owner::reconcile(&mut harness.store).unwrap();
    assert!(tickets.iter().all(|ticket| harness.store.generation_status(ticket).unwrap().phase == Phase::Cancelled));
}

#[tokio::test]
async fn reconcile_moves_entries_that_keep_failing_behind_the_others() {
    let server = serve(Vec::new()).await;
    let mut harness = setup_many(&server.origin, &["conversation-2", "conversation-3"]);
    let mut readies = Vec::new();
    for conversation in ["conversation", "conversation-2", "conversation-3"] { readies.push(harness.ready_in(conversation, RegistryLimits::PRODUCTION).await); }
    let tickets: Vec<Ticket> = readies.iter().map(|ready| ready.ticket().clone()).collect();
    drop(readies);
    // The two oldest entries keep failing, as an unresolved offer would.
    let failing = tickets[..2].to_vec();
    let mut resolve = |store: &mut PersistentStore, ticket: &Ticket| {
        if failing.contains(ticket) { Err(StoreError::CommitBusy) } else { owner::resolve_owner(store, ticket) }
    };
    for _ in 0..2 { owner::reconcile_limited(&mut harness.store, 2, &mut resolve).unwrap(); }
    let phases: Vec<Phase> = tickets.iter().map(|ticket| harness.store.generation_status(ticket).unwrap().phase).collect();
    assert_eq!(phases, [Phase::Running, Phase::Running, Phase::Cancelled]);
    owner::reconcile(&mut harness.store).unwrap();
    assert!(tickets.iter().all(|ticket| harness.store.generation_status(ticket).unwrap().phase == Phase::Cancelled));
}

#[tokio::test]
async fn an_abandoned_entry_on_a_stale_target_resolves_its_offer_and_ends_stale() {
    let server = serve(vec![reply(r#""Committed before the switch.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    harness.output_faults(vec![None, Some(Fault::LoseReply), Some(Fault::Unavailable)]);
    assert!(finish(harness.execute(ready)).await.result.is_err());
    let scope = owner::scope(&harness.store).unwrap();
    assert!(owner::registered(&scope, &ticket));
    let selection = harness.store.external_selection().unwrap();
    harness.store.lww_switch_target(&lww::Header { binding_authority: harness.store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() },
        &BindingSelectionChange { expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(), target: SyncTarget::None,
            library_id: None, target_id: None, inspection_id: None, initial_publication: false }).unwrap();
    // The offer's receipt outlives the switch: it resolves once, and the record ends Stale and leaves the registry.
    let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
    assert_eq!((status.phase, status.pending_commit), (Phase::Stale, false));
    assert!(!owner::registered(&scope, &ticket));
    let OutputState::Committed(receipt) = harness.evidence(&ticket).output else { panic!("output receipt") };
    assert_eq!(status.committed_revision, Some(receipt.receipt_revision));
    assert_eq!(harness.messages().len(), 4);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn active_generations_list_reserved_and_running_records_without_writing() {
    let server = serve(vec![reply(r#""Done.""#, None)]).await;
    let mut harness = setup_many(&server.origin, &["conversation-2", "conversation-3"]);
    let done = harness.ready().await;
    assert_eq!(phase(&finish(harness.execute(done)).await), Phase::Completed);
    let running = harness.ready_in("conversation-2", RegistryLimits::PRODUCTION).await;
    let reserved = harness.reserve_in("conversation-3");
    let before = journal(&harness.store);
    let active = service::active_generations(&harness.store).unwrap();
    let entry = |ticket: &Ticket, conversation: &str, phase: Phase| ActiveGeneration {
        ticket: ticket.clone(), library_identity: harness.store.library_identity().unwrap(), character_id: "character".into(), conversation_id: conversation.into(), phase };
    assert_eq!(active, [entry(running.ticket(), "conversation-2", Phase::Running), entry(&reserved, "conversation-3", Phase::Reserved)]);
    assert_eq!(serde_json::to_value(&active[1]).unwrap(),
        json!({"ticket": serde_json::to_value(&reserved).unwrap(), "libraryIdentity": harness.store.library_identity().unwrap(), "characterId": "character", "conversationId": "conversation-3", "phase": "reserved"}));
    assert_eq!(journal(&harness.store), before);
}

fn switch_binding(store: &mut PersistentStore) { bind(store, SyncTarget::None) }

fn bind(store: &mut PersistentStore, target: SyncTarget) {
    let identity = |id: &str| (target != SyncTarget::None).then(|| id.to_owned());
    let (library_id, target_id) = (identity("synthetic-library"), identity("synthetic-target"));
    let selection = store.external_selection().unwrap();
    store.lww_switch_target(&lww::Header { binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() },
        &BindingSelectionChange { expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(), target,
            library_id, target_id, inspection_id: None, initial_publication: false }).unwrap();
}

#[tokio::test]
async fn lost_memory_effect_reply_resolves_once_and_sends_nothing() {
    let server = serve(vec![reply(r#""unused""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let since = now_millis();
    let mut ready = harness.ready_unowned();
    // Legacy ready turns have no metadata plan, so Memory still owns their marker write.
    ready.set_prepared_variables(Default::default());
    let ticket = ready.ticket().clone();
    let revision = harness.store.revision().unwrap();
    // The claim segment commits the memory marker, then loses the journal's resolution and the reply.
    harness.faults(vec![None, Some(Fault::LoseReply)]);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.dispatch, evidence.failure), (DispatchState::None, failure("interrupted", Some("dispatch-claim"), Some("dispatch"))));
    assert!(!evidence.status.pending_commit);
    assert_eq!((harness.store.revision().unwrap(), evidence.status.committed_revision), (revision + 1, Some(revision + 1)));
    assert_send_effects(&harness, since);
    assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Failed);
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert_eq!((server.requests().len(), harness.messages().len()), (0, 3));
}

// Holds device admission on another connection, as a renderer command's commit does, until `release` fires.
fn hold_admission(store: &PersistentStore) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let renderer = store.open_native_job_store().unwrap();
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || renderer.holding_admission(|| { held.send(()).unwrap(); let _ = released.recv(); }).unwrap());
    holding.recv().unwrap();
    (release, holder)
}

fn admission_wait(deadline: std::time::Duration) -> lww::AdmissionWait {
    lww::AdmissionWait { deadline, first_pause: std::time::Duration::from_millis(5), max_pause: std::time::Duration::from_millis(20) }
}

#[tokio::test]
async fn the_dispatch_claim_waits_within_its_bound_for_device_admission_a_renderer_command_holds() {
    // Only an unowned Ready leaves Variables or Memory to these segments; the owned preparation's own commits wait in
    // `async_preparing_commits_wait_within_their_bound_for_device_admission_a_renderer_command_holds`.
    for legacy_memory in [false, true] { for bounded in [false, true] {
        let server = serve(vec![reply(r#""Done.""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let mut ready = harness.ready_unowned();
        if legacy_memory { ready.set_prepared_variables(Default::default()); }
        let (ticket, revision) = (ready.ticket().clone(), harness.store.revision().unwrap());
        let deadline = std::time::Duration::from_millis(if bounded { 150 } else { 10_000 });
        harness.access.store.lock().unwrap().set_admission_wait(admission_wait(deadline));
        let (entered, reached) = oneshot::channel();
        let (resume, resumed) = mpsc::channel();
        // Terminal settlement follows the Variables timeout, or the legacy claim's Memory timeout.
        let mut limits = OwnerLimits::production();
        if bounded {
            // Only the wait within the segments is left.
            limits.receive_wait = std::time::Duration::ZERO;
            let mut faults = vec![None, Some(Fault::Hold { entered, release: resumed })];
            if legacy_memory { faults.insert(1, None); }
            harness.faults(faults);
        }
        let (release, holder) = hold_admission(&harness.store);
        let task = harness.execute_with(ready, limits);
        let reached = if bounded {
            Some(tokio::time::timeout(std::time::Duration::from_secs(60), reached).await)
        } else { tokio::time::sleep(std::time::Duration::from_millis(100)).await; None };
        // Read before releasing admission, and clean every held boundary before asserting the result.
        let observed = (harness.store.revision().unwrap(), server.requests().len());
        let released = release.send(());
        let joined = holder.join();
        let _ = resume.send(());
        released.unwrap();
        joined.unwrap();
        if let Some(reached) = reached { reached.expect("terminal settlement was not reached").unwrap(); }
        assert_eq!(observed, (revision, 0));
        let execution = finish(task).await;
        let evidence = harness.evidence(&ticket);
        if bounded {
            assert_eq!(phase(&execution), Phase::Failed);
            let descriptor = if legacy_memory { failure("interrupted", Some("store-busy"), Some("dispatch")) }
                else { failure("interrupted", Some("store-busy"), Some("preparation")) };
            assert_eq!((evidence.dispatch, evidence.failure), (DispatchState::None, descriptor));
            assert_eq!((server.requests().len(), harness.messages().len()), (0, 3));
            assert_eq!(harness.store.revision().unwrap(), revision);
        } else {
            assert_eq!(phase(&execution), Phase::Completed);
            assert_eq!((server.requests().len(), harness.messages().len()), (1, 4));
        }
    } }
}

// Another device's changes arrive in steps, and every other commit is refused until the last one.
fn begin_receive(store: &mut PersistentStore) -> receive_batches::Capability {
    let source = receive_batches::Source::Drain { binding_authority: store.lww_binding_authority().unwrap() };
    let candidate = store.prepare_native_receive(&source).unwrap();
    let request = receive_batches::BeginRequest { candidate: candidate.clone(), source, native_baseline: None };
    store.waiting_for_admission(|store| store.begin_local_native_receive(&request)).unwrap();
    assert!(store.generation_blocking_receive().unwrap().is_some());
    candidate
}

fn finish_receive(store: &PersistentStore, capability: &receive_batches::Capability) {
    for _ in 0..100 {
        let state = store.read_native_receive_state(capability).unwrap();
        if state.phase == receive_batches::Phase::Sealed { return; }
        store.advance_local_native_receive(&receive_batches::AdvanceRequest { capability: capability.clone(),
            expected_progress_token: state.progress_token, generating: vec![] }).unwrap();
    }
    panic!("the receive did not finish");
}

// Reports the first segment after `skipped` ones once it has ended. Every look at an unfinished receive is one segment.
fn after_segment(harness: &Harness, skipped: usize) -> impl std::future::Future<Output = ()> {
    let (ended, segment) = oneshot::channel();
    let mut faults = (0..skipped).map(|_| None).collect::<Vec<_>>();
    faults.push(Some(Fault::After(Box::new(move |_| { let _ = ended.send(()); }))));
    harness.faults(faults);
    async move { tokio::time::timeout(std::time::Duration::from_secs(10), segment).await.expect("the send did not keep waiting").unwrap() }
}

// The process that sent the request has ended, and another one opens the library.
fn restart_owner(store: &PersistentStore, ticket: &Ticket) {
    let mut stored: Value = serde_json::from_str(&journal(store)).unwrap();
    stored["journal"]["records"][ticket.sequence.0.to_string()]["session"] = json!(uuid::Uuid::new_v4().to_string());
    store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?1 WHERE key=?2", [stored.to_string().as_str(), JOURNAL_KEY]).unwrap();
}

// The process ends while its write still waits for the receive, which the next process finishes.
fn restart_during_receive(store: &mut PersistentStore, ticket: &Ticket, receive: &receive_batches::Capability) {
    restart_owner(store, ticket);
    finish_receive(store, receive);
    assert_eq!(store.generation_recover(ticket).unwrap().phase, Phase::Interrupted);
}

#[tokio::test]
async fn a_send_waits_for_a_receive_before_its_request_and_sends_nothing_when_it_cannot() {
    for case in ["preparation", "ends", "outlives", "stop"] {
        let server = serve(vec![reply(r#""Done.""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let since = now_millis();
        let ticket = harness.reserve();
        if case == "preparation" {
            let receive = begin_receive(&mut harness.store);
            let waiting = after_segment(&harness, 3);
            let preparing = harness.preparing(&ticket);
            waiting.await;
            finish_receive(&harness.store, &receive);
            assert!(matches!(prepared(preparing).await, Ok(ReadyPreparation::Ready(_))));
            assert_send_effects(&harness, since);
            continue;
        }
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let receive = begin_receive(&mut harness.store);
        let waiting = after_segment(&harness, if case == "outlives" { 0 } else { 3 });
        let mut limits = OwnerLimits::production();
        if case == "outlives" { limits.receive_wait = std::time::Duration::from_millis(50); }
        let task = harness.execute_with(ready, limits);
        waiting.await;
        assert!(server.requests().is_empty(), "{case}");
        match case {
            "ends" => finish_receive(&harness.store, &receive),
            "stop" => { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            _ => {}
        }
        let execution = finish(task).await;
        if case == "ends" {
            assert_eq!(phase(&execution), Phase::Completed);
            assert_output_row(&harness, &ticket, &execution, "Done.");
            assert_eq!(server.requests().len(), 1);
        } else {
            finish_receive(&harness.store, &receive);
            let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
            assert_eq!(status.phase, if case == "stop" { Phase::Cancelled } else { Phase::Failed }, "{case}: {:?}", execution.diagnostic);
            assert_eq!(harness.evidence(&ticket).failure,
                if case == "stop" { None } else { failure("interrupted", Some("receive-pending"), Some("dispatch")) }, "{case}");
            assert_eq!((server.requests().len(), harness.messages().len()), (0, harness.message_count), "{case}");
        }
        assert_send_effects(&harness, since);
    }
}

// A receive that starts after a segment has looked for one would refuse the commit of that segment.
#[tokio::test]
async fn no_receive_starts_between_the_look_of_a_send_and_its_commit() {
    let server = serve(vec![reply(r#""Done.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let since = now_millis();
    let ticket = harness.reserve();
    let started = Arc::new(Mutex::new(Vec::new()));
    harness.faults((0..32).map(|_| {
        let started = started.clone();
        Some(Fault::Before(Box::new(move |store: &mut PersistentStore| {
            let mut other = store.open_native_job_store().unwrap();
            lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_commit| {
                let source = receive_batches::Source::Drain { binding_authority: other.lww_binding_authority().unwrap() };
                let candidate = other.prepare_native_receive(&source).unwrap();
                let begun = other.begin_local_native_receive(&receive_batches::BeginRequest { candidate, source, native_baseline: None });
                started.lock().unwrap().push(begun.is_ok());
            })));
        })))
    }).collect());
    let ready = prepared(harness.preparing(&ticket)).await;
    assert!(matches!(ready, Ok(ReadyPreparation::Ready(_))), "{:?}", started.lock().unwrap());
    let Ok(ReadyPreparation::Ready(ready)) = ready else { unreachable!() };
    let execution = finish(harness.execute_with(ready, OwnerLimits::production())).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", started.lock().unwrap());
    harness.faults(Vec::new());
    let started = started.lock().unwrap().clone();
    assert!(started.len() > 1 && !started.contains(&true), "{started:?}");
    assert_output_row(&harness, &ticket, &execution, "Done.");
    assert_eq!(server.requests().len(), 1);
    assert_send_effects(&harness, since);
    let receive = begin_receive(&mut harness.store);
    finish_receive(&harness.store, &receive);
}

fn database(store: &PersistentStore, holder: &str) -> std::path::PathBuf {
    if holder == "library" { return store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE); }
    store.device_store().unwrap().connection().path().unwrap().into()
}

// Another connection writes to one of the two databases, or commits, until `release` fires.
fn hold_store(store: &PersistentStore, holder: &str) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    if holder == "admission" { return hold_admission(store); }
    let writer = rusqlite::Connection::open(database(store, holder)).unwrap();
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        held.send(()).unwrap();
        let _ = released.recv();
        writer.execute_batch("ROLLBACK").unwrap();
    });
    holding.recv().unwrap();
    (release, holder)
}

#[tokio::test]
async fn a_send_waits_for_another_writer_of_the_store_and_names_one_that_stays() {
    for holder in ["device", "library", "admission"] { for case in ["preparation", "ends", "outlives", "stop"] {
        let name = format!("{case}, {holder}");
        let server = serve(vec![reply(r#""Done.""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let since = now_millis();
        let ticket = harness.reserve();
        let ready = if case == "preparation" { None } else { Some(harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await) };
        // The waits within a segment are short, so only the one outside them can carry the send.
        {
            let mut store = harness.access.store.lock().unwrap();
            store.set_admission_wait(admission_wait(std::time::Duration::from_millis(20)));
            store.device_store().unwrap().connection().busy_timeout(std::time::Duration::from_millis(20)).unwrap();
        }
        let (release, held) = hold_store(&harness.store, holder);
        let waiting = after_segment(&harness, if case == "outlives" { 0 } else { 3 });
        let Some(ready) = ready else {
            let preparing = harness.preparing(&ticket);
            waiting.await;
            release.send(()).unwrap();
            held.join().unwrap();
            let prepared = prepared(preparing).await;
            assert!(matches!(prepared, Ok(ReadyPreparation::Ready(_))), "{name}: {prepared:?}");
            assert_send_effects(&harness, since);
            continue;
        };
        let mut limits = OwnerLimits::production();
        if case == "outlives" { limits.receive_wait = std::time::Duration::from_millis(50); }
        let task = harness.execute_with(ready, limits);
        waiting.await;
        assert!(server.requests().is_empty(), "{name}");
        // Stop reaches the owner before it is stored.
        if case == "stop" { assert_eq!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live, "{name}"); }
        if case == "ends" { release.send(()).unwrap(); }
        let execution = finish(task).await;
        if case != "ends" { release.send(()).unwrap(); }
        held.join().unwrap();
        match case {
            "ends" => {
                assert_eq!(phase(&execution), Phase::Completed, "{name}");
                assert_output_row(&harness, &ticket, &execution, "Done.");
                assert_eq!(server.requests().len(), 1, "{name}");
            }
            "stop" => {
                assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Cancelled, "{name}: {:?}", execution.diagnostic);
                assert_eq!((server.requests().len(), harness.messages().len()), (0, harness.message_count), "{name}");
            }
            // The claim of the request writes to the device store alone, and the reply needs both.
            _ if holder == "device" => {
                let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
                assert_eq!((status.phase, harness.evidence(&ticket).failure),
                    (Phase::Failed, failure("interrupted", Some("store-busy"), Some("dispatch"))), "{name}");
                assert_eq!((server.requests().len(), harness.messages().len()), (0, harness.message_count), "{name}");
            }
            _ => {
                assert!(execution.result.is_err(), "{name}: {:?}", execution.result);
                assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Completed, "{name}");
                assert_eq!((server.requests().len(), harness.messages().len()), (1, harness.message_count + 1), "{name}");
                assert_eq!(harness.messages().last().unwrap()["data"], "Done.", "{name}");
            }
        }
        assert_send_effects(&harness, since);
    } }
}

#[tokio::test]
async fn a_step_keeps_its_turn_behind_a_writer_that_ends_soon() {
    for holder in ["device", "library", "admission"] {
        let harness = setup("http://127.0.0.1:9", json!({}), None);
        let (release, held) = hold_store(&harness.store, holder);
        let gave_up_its_turn = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let again = gave_up_its_turn.clone();
        harness.faults(vec![Some(Fault::Before(Box::new(move |_: &mut PersistentStore| {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                release.send(()).unwrap();
            });
        }))), Some(Fault::Before(Box::new(move |_| again.store(true, std::sync::atomic::Ordering::Release))))]);
        let mut wait = owner::ReceiveWait::new(Vec::new(), owner::RECEIVE_WAIT);
        Arc::get_mut(&mut wait).unwrap().look = std::time::Duration::from_secs(10);
        let access: Arc<dyn OwnerStore> = harness.access.clone();
        owner::joined(wait.segment(&access, |store, _| store.revision())).await.unwrap();
        assert!(!gave_up_its_turn.load(std::sync::atomic::Ordering::Acquire), "{holder}");
        held.join().unwrap();
    }
}

// The end of a stream writes its text twice, so the other writer has to outlast both writes.
#[tokio::test]
async fn the_text_of_a_stream_that_ends_beside_another_writer_is_stored_once_the_writer_ends() {
    for holder in ["device", "library", "admission"] { for case in ["stop", "cancel", "error"] {
        let name = format!("{case}, {holder}");
        let release = Arc::new(Notify::new());
        let part = |content: &str, done: bool| stream_line(&json!({"model":"synthetic-model","created_at":"2026-10-25T00:00:00Z",
            "message":{"role":"assistant","content":content},"done":done}));
        let first = (part("Paid reply.", false), None);
        let server = serve(vec![if case == "error" { Reply::InterruptedStream(vec![first, (b"{".to_vec(), Some(release.clone()))]) }
            else { Reply::Stream(vec![first, (part("", true), Some(release.clone()))]) }]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let mut limits = OwnerLimits::production();
        limits.stream_checkpoint_interval = std::time::Duration::from_secs(120);
        limits.receive_wait = std::time::Duration::from_millis(50);
        let short = std::time::Duration::from_millis(20);
        for store in [&mut harness.store, &mut *harness.access.store.lock().unwrap()] {
            store.set_admission_wait(admission_wait(short));
            store.set_writer_wait(short);
        }
        let task = harness.execute_with(ready, limits);
        server.seen().await;
        let scope = owner::scope(&harness.store).unwrap();
        assert_eq!(&*live_text(&owner::stream_output(&scope, &ticket).unwrap()).await, "Paid reply.", "{name}");
        let (free, held) = hold_store(&harness.store, holder);
        match case {
            "stop" => assert_eq!(owner::signal(&scope, &ticket, CancelReason::User), owner::Presence::Live, "{name}"),
            // The device store takes the Stop only once it is free and no other commit runs.
            "cancel" => assert_eq!(service::cancel_generation(&mut harness.store, &ticket).is_ok(), holder == "library", "{name}"),
            _ => release.notify_one(),
        }
        let execution = finish(task).await;
        assert!(execution.result.is_err(), "{name}: {:?}", execution.result);
        assert!(service::resolve_owner(&mut harness.store, &ticket).is_err(), "{name}");
        assert_eq!((harness.store.generation_status(&ticket).unwrap().phase, harness.messages().len()), (Phase::Running, harness.message_count), "{name}");
        free.send(()).unwrap();
        held.join().unwrap();
        let expected = if case == "error" { Phase::Failed } else { Phase::Cancelled };
        for _ in 0..2 { assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, expected, "{name}"); }
        assert_eq!(harness.messages()[harness.message_count..].iter().map(|row| &row["data"]).collect::<Vec<_>>(), ["Paid reply."], "{name}");
    } }
}

// A receive stages its page without the admission of commits, so it can begin after a commit has reserved its write.
#[tokio::test]
async fn a_commit_of_a_send_waits_for_a_page_that_is_staged_after_its_look() {
    let server = serve(vec![reply(r#""Done.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let since = now_millis();
    let ticket = harness.reserve();
    let staged = Arc::new(AtomicUsize::new(0));
    let device = database(&harness.store, "device");
    let faults = || (0..32).map(|_| {
        let (staged, device) = (staged.clone(), device.clone());
        Some(Fault::Before(Box::new(move |_: &mut PersistentStore| {
            lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                let page = rusqlite::Connection::open(device).unwrap();
                page.execute_batch("BEGIN IMMEDIATE").unwrap();
                staged.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    page.execute_batch("ROLLBACK").unwrap();
                });
            })));
        })))
    }).collect::<Vec<_>>();
    harness.faults(faults());
    let ready = match prepared(harness.preparing(&ticket)).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("not ready: {other:?}"),
    };
    let preparing = staged.load(std::sync::atomic::Ordering::SeqCst);
    assert!(preparing > 0);
    harness.faults(faults());
    let execution = finish(harness.execute_with(ready, OwnerLimits::production())).await;
    harness.faults(Vec::new());
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert!(staged.load(std::sync::atomic::Ordering::SeqCst) > preparing);
    assert_output_row(&harness, &ticket, &execution, "Done.");
    assert_eq!(server.requests().len(), 1);
    assert_send_effects(&harness, since);
}

#[tokio::test]
async fn a_reply_that_arrives_during_a_receive_is_stored_once_the_receive_ends() {
    // The receive ends within the wait, outlives it, or outlives the process that sent the request, which can also end
    // during the wait. Stop and a lost connection to the provider end the turn meanwhile.
    for (streaming, case) in [(false, "ends"), (false, "outlives"), (false, "restart"), (false, "killed"), (false, "stop"),
        (true, "ends"), (true, "outlives"), (true, "restart"), (true, "killed"), (true, "stop"), (true, "error"), (true, "error-restart")] {
        let name = format!("{case}, streaming={streaming}");
        let release = Arc::new(Notify::new());
        let part = |content: &str, done: bool| stream_line(&json!({"model":"synthetic-model","created_at":"2026-10-25T00:00:00Z",
            "message":{"role":"assistant","content":content},"done":done}));
        let server = serve(vec![match (streaming, case) {
            (false, _) => gated(&release, reply(r#""{{addvar::counter::1}}Paid reply.""#, None)),
            (true, "error" | "error-restart") => Reply::InterruptedStream(vec![(part("Paid reply.", false), None), (b"{".to_vec(), Some(release.clone()))]),
            (true, _) => Reply::Stream(vec![(part("Paid reply.", false), None), (part("", true), Some(release.clone()))]),
        }]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":streaming},"conversation":{"scriptstate":{"$counter":"0"}}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let mut limits = OwnerLimits::production();
        // No periodic save takes the observed segment or keeps the text for a restart.
        limits.stream_checkpoint_interval = std::time::Duration::from_secs(120);
        if matches!(case, "outlives" | "restart") { limits.receive_wait = std::time::Duration::from_millis(50); }
        let task = harness.execute_with(ready, limits);
        server.seen().await;
        if streaming {
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            assert_eq!(&*live_text(&live).await, "Paid reply.", "{name}");
        }
        let receive = begin_receive(&mut harness.store);
        // The response context is read first, then the reply is offered.
        let waiting = after_segment(&harness, match case { "ends" | "killed" | "stop" => 3, "error" | "error-restart" => 0, _ => 1 });
        release.notify_one();
        waiting.await;
        assert_eq!(harness.messages().len(), harness.message_count, "{name}");
        if case == "stop" { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        if case == "ends" { finish_receive(&harness.store, &receive); }
        let expected = match case { "stop" => Phase::Cancelled, "error" | "error-restart" => Phase::Failed,
            "restart" | "killed" => Phase::Interrupted, _ => Phase::Completed };
        if case == "killed" { restart_during_receive(&mut harness.store, &ticket, &receive); }
        let execution = finish(task).await;
        if case == "ends" {
            assert_eq!(phase(&execution), expected, "{name}");
        } else if case != "killed" {
            assert!(execution.result.is_err(), "{name}: {:?}", execution.result);
            assert!(service::resolve_owner(&mut harness.store, &ticket).is_err(), "{name}");
            assert_eq!((harness.store.generation_status(&ticket).unwrap().phase, harness.messages().len()),
                (Phase::Running, harness.message_count), "{name}");
            finish_receive(&harness.store, &receive);
            if case.ends_with("restart") {
                restart_owner(&harness.store, &ticket);
                assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, expected, "{name}");
            }
        }
        for _ in 0..2 { assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, expected, "{name}"); }
        let messages = harness.messages();
        assert_eq!(messages.len(), harness.message_count + 1, "{name}");
        assert_eq!(messages.last().unwrap()["data"], "Paid reply.", "{name}");
        // Only the saved text survives the process, and a stream carries no variable command here.
        let counter = if streaming || matches!(case, "restart" | "killed") { "0" } else { "1" };
        assert_eq!(harness.conversation()["scriptstate"]["$counter"], counter, "{name}");
        assert_eq!(server.requests().len(), 1, "{name}");
    }
}

// `sendChat` builds `promptInfo` before it prepares the request, so the row keeps what the send started with whatever the
// setting and the toggles become while the reply is pending.
#[tokio::test]
async fn prompt_info_inside_chat_stores_the_prompt_info_the_send_started_with() {
    let toggles = |value: &str| ["toggle_flag", "toggle_mode"].into_iter().map(|name| lww::UnitMutation::Set {
        key: UnitKey::new(&["toggle", name]).unwrap(), value: json!(value) }).collect::<Vec<_>>();
    for enabled in [true, false] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""Reply with prompt info.""#, None))]).await;
        let mut harness = setup(&server.origin, json!({
            "promptInfoInsideChat": enabled,
            "explicitGlobalChatVariables": {"toggle_flag": "1", "toggle_mode": "1"},
            "modules": [{"id": "toggles", "name": "Synthetic toggles", "customModuleToggle": "flag=Flag\nmode=Mode=select=Low,High\nunset=Unset=select=First,Second"}],
            "enabledModules": ["toggles"],
        }), None);
        let ready = harness.ready().await;
        let task = harness.execute(ready);
        server.seen().await;
        harness.commit(WorkingSetCommit { unit_mutations: Some(toggles("0")),
            root_mutations: Some(vec![RootMutation::Set { key: "promptInfoInsideChat".into(), value: json!(!enabled) }]), ..Default::default() });
        let root = harness.store.read_root(None).unwrap().value;
        assert_eq!((&root["promptInfoInsideChat"], &root["explicitGlobalChatVariables"]["toggle_flag"]), (&json!(!enabled), &json!("0")));
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed);
        let row = harness.messages().last().unwrap().clone();
        assert_eq!(row["data"], "Reply with prompt info.");
        let started = json!({"promptName": "Synthetic preset", "promptToggles": [{"key": "Flag", "value": "ON"}, {"key": "Mode", "value": "High"},
            {"key": "Unset", "value": "First"}]});
        assert_eq!(row["promptInfo"], if enabled { started } else { json!({}) }, "enabled at start: {enabled}");
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn prompt_text_info_matches_the_typescript_send_oracle() {
    let (inputs, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/prompt-info/text.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/prompt-info/text.expected.json"));
    let cases = inputs["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 2);
    for (case, expected) in cases.iter().zip(oracle["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(expected["id"], id);
        let server = serve(vec![reply(r#""Synthetic reply.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root": {"promptInfoInsideChat": true, "promptTextInfoInsideChat": true},
            "preset": case["presets"][0],
        }));
        let ready = harness.ready().await;
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed, "{id}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["messages"], expected["result"]["messages"], "{id}: provider messages");
        let rows = harness.messages();
        let row = rows.last().unwrap();
        assert_eq!(row["data"], "Synthetic reply.");
        assert_eq!(row["promptInfo"], expected["result"]["promptInfo"], "{id}: stored prompt info");
    }
}

#[tokio::test]
async fn prompt_text_info_inside_chat_appends_to_empty_metadata_after_wire_lua() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let listener = r#"
        listenEdit("editRequest", function(id, value)
            local trace = getChatVar(id, "order") .. ":" .. tostring(#value)
            setChatVar(id, "order", trace)
            value[#value + 1] = {role = "user", content = trace, extra = true}
            return value
        end)
    "#;
    for (info, text) in [(true, true), (true, false), (false, true)] {
        let server = serve(vec![reply(r#""Synthetic reply.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root": {"promptInfoInsideChat": info, "promptTextInfoInsideChat": text},
            "character": {"triggerscript": [{"comment":"","type":"start","conditions":[],
                "effect":[{"type":"triggerlua","code":listener}]}]},
            "conversation": {"scriptstate": {"$order":"start"}},
        }));
        let ready = harness.ready().await;
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let mut wire: Value = serde_json::from_str(ORACLE_REQUEST).unwrap();
        wire["messages"].as_array_mut().unwrap().push(json!({"role":"user","content":"start:10"}));
        assert_eq!(body["messages"], wire["messages"]);
        let mut expected = if info { json!({"promptName":"Synthetic preset","promptToggles":[]}) } else { json!({}) };
        if info && text {
            expected["promptText"] = json!([{"role":"user","content":"start:10:0","extra":true}]);
        }
        let saved = harness.conversation();
        let row = saved["message"].as_array().unwrap().last().unwrap();
        assert_eq!(row["promptInfo"], expected, "stored prompt info after Lua: info={info}, text={text}");
        assert_eq!(saved["scriptstate"]["$order"], if info && text { "start:10:0" } else { "start:10" });
    }
}

#[tokio::test]
async fn a_retargeted_pending_entry_ends_stale_and_frees_its_target_at_the_cap() {
    let server = serve(vec![reply(r#""Committed before the switch.""#, None), reply(r#""Sent after the switch.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let limits = RegistryLimits { capacity: 1, pass: 0 };
    let ready = harness.ready_in("conversation", limits).await;
    let ticket = ready.ticket().clone();
    harness.output_faults(vec![None, Some(Fault::LoseReply), Some(Fault::Unavailable)]);
    assert!(finish(harness.execute(ready)).await.result.is_err());
    assert!(harness.store.generation_status(&ticket).unwrap().pending_commit);
    switch_binding(&mut harness.store);
    // The full pass at the cap resolves the entry: its receipt settles, the record ends Stale, and the target is free.
    let next = harness.ready_in("conversation", limits).await;
    let status = harness.store.generation_status(&ticket).unwrap();
    assert_eq!((status.phase, status.pending_commit), (Phase::Stale, false));
    assert!(!owner::registered(&owner::scope(&harness.store).unwrap(), &ticket));
    let next_ticket = next.ticket().clone();
    let execution = finish(harness.execute(next)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    let messages = harness.messages();
    assert_eq!(messages.len(), 5);
    assert_eq!((messages[3]["data"].as_str(), messages[4]["data"].as_str()), (Some("Committed before the switch."), Some("Sent after the switch.")));
    assert_eq!(messages[4]["chatId"].as_str(), Some(harness.store.generation_status(&next_ticket).unwrap().message_id.as_str()));
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn an_unrelated_commit_racing_the_output_commit_retries_and_completes() {
    let server = serve(vec![reply(r#""Raced reply.""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let mut racer = harness.store.open_native_job_store().unwrap();
    harness.output_faults(vec![None, Some(Fault::Race(Box::new(move || {
        racer.commit(&WorkingSetCommit { expected_revision: racer.revision().unwrap(),
            root_mutations: Some(vec![RootMutation::Set { key: "language".into(), value: json!("ko") }]), ..Default::default() }).unwrap();
    })))]);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    assert_output_row(&harness, &ticket, &execution, "Raced reply.");
    assert_eq!(harness.store.read_root(None).unwrap().value["language"], "ko");
    assert_eq!(server.requests().len(), 1);
}

// The observation the TS oracle records for the output row; object key order is not part of the stored value.
fn output_observation(row: &Value, from: u64, to: u64) -> Value {
    let sorted = |value: &Value| { let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect(); keys.sort(); keys };
    let info = &row["generationInfo"];
    let timing = &info["stageTiming"];
    json!({
        "keys": sorted(row), "role": row["role"], "saying": row["saying"], "text": row["data"],
        "timeWithinSend": row["time"].as_u64().is_some_and(|time| time >= from && time <= to),
        "chatIdIsGenerationId": row["chatId"].as_str().is_some_and(|id| !id.is_empty() && info["generationId"].as_str() == Some(id)),
        "promptInfo": row["promptInfo"],
        "generationInfo": { "keys": sorted(info), "model": info["model"], "inputTokens": info["inputTokens"],
            "outputTokens": info["outputTokens"], "maxContext": info["maxContext"], "stopReason": info["stopReason"], "truncated": info["truncated"],
            "tokenBreakdown": info["tokenBreakdown"], "stageTimingKeys": sorted(timing),
            "stageTimingWholeMilliseconds": timing.as_object().unwrap().values().all(Value::is_u64), "stage2": timing["stage2"] },
    })
}

#[tokio::test]
#[ignore = "requires the real TypeScript Ollama preparation oracle output"]
async fn send_effects_and_output_metadata_match_the_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_OLLAMA_PREPARATION_ORACLE").expect("synthetic TS oracle path");
    // The app's generation setup, which starts the Lua thread the start triggers' Lua runs on. The process keeps the
    // first navigator value, so this is the one the command tests send.
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let fixture = text_fixture();
    assert_eq!(oracle["effects"].as_array().unwrap().len(), fixture["effects"].as_array().unwrap().len());
    let mut record_rows = Vec::new();
    let runs = oracle["effects"].as_array().unwrap().iter().flat_map(|expected| {
        let case = fixture["effects"].as_array().unwrap().iter().find(|case| case["id"] == expected["id"]).unwrap();
        let windowed = (case["observeRecords"] == true).then_some((case, expected, true));
        std::iter::once((case, expected, false)).chain(windowed)
    });
    for (case, expected, windowed) in runs {
        let (id, outcome) = (expected["id"].as_str().unwrap(), expected["outcome"].as_str().unwrap());
        let replies = match outcome {
            "provider-failure" => vec![Reply::Respond { status: match case["status"].as_u64().unwrap_or(500) {
                500 => "500 Internal Server Error", 503 => "503 Service Unavailable", 429 => "429 Too Many Requests", other => panic!("{id}: {other}"),
            }, body: br#"{"error":"Synthetic provider failure."}"#.to_vec() }],
            "abort" => vec![Reply::HoldHeaders],
            // The connection closes without a response, as the fetch TS sees fail; a stopped send makes no request.
            "network-failure" | "stop" => Vec::new(),
            _ => vec![reply(r#""Synthetic effect response.""#, None)],
        };
        let server = serve(replies).await;
        let mut database = expected["database"].clone();
        if outcome != "invalid-host" { database["ollamaURL"] = json!(server.origin); }
        let mut harness = setup_database(database);
        if case["observeLore"] == true { harness.intent.host = Some(output_host(false)); }
        if windowed { harness.intent.history_window = Some(super::inputs::HistoryWindowRequest { multiplier: 1.0 }); }
        // The route refuses a trigger row before reservation, with the name its `decline` holds.
        if let Some(name) = case["decline"].as_str() {
            let error = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_err();
            assert!(matches!(&error, GenerationError::Preparation(PreparationError::Unsupported(refused)) if refused == name), "{id}: {error:?}");
            assert!(server.requests().is_empty(), "{id}");
            continue;
        }
        let stored = harness.messages().len();
        let from = now_millis();
        let ticket = harness.reserve();
        match harness.prepare(&ticket).await.unwrap() {
            ReadyPreparation::Ready(ready) => {
                if outcome == "abort-before-request" { assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live)); }
                let task = harness.execute(ready);
                if outcome == "abort" {
                    server.seen().await;
                    service::cancel_generation(&mut harness.store, &ticket).unwrap();
                }
                let expected_phase = match outcome { "success" => Phase::Completed, "provider-failure" | "network-failure" | "invalid-host" => Phase::Failed, "abort" | "abort-before-request" => Phase::Cancelled, other => panic!("{id}: {other}") };
                let execution = finish(task).await;
                assert_eq!(phase(&execution), expected_phase, "{id}");
                // The failure reports the message TS rejects the send with.
                if matches!(outcome, "provider-failure" | "invalid-host") {
                    let message = execution.diagnostic.as_ref().and_then(|diagnostic| diagnostic.message.as_deref()).map(String::from_utf16_lossy);
                    assert_eq!(message.as_deref(), Some(expected["error"].as_str().unwrap()), "{id}");
                }
            }
            // A start trigger's Lua that fails to load fails the send, as TS's trigger error does.
            ReadyPreparation::Failed { error, .. } => assert!(match outcome {
                "context-failure" => error == PreparationError::ContextLimit,
                "trigger-error" => matches!(&error, PreparationError::Trigger { cause, .. } if cause == "trigger-error"),
                _ => false,
            }, "{id}: {error:?}"),
            // The start trigger stopped the send before the request: Cancelled, with no error.
            ReadyPreparation::Existing(status) => assert_eq!((outcome, status.phase, status.preparation_error), ("stop", Phase::Cancelled, None), "{id}"),
        }
        // One attempt whatever `requestRetrys` holds, as TS makes.
        let request_expected = matches!(outcome, "success" | "provider-failure" | "network-failure" | "abort");
        assert_eq!(server.requests().len() as u64, expected["requests"].as_u64().unwrap(), "{id}");
        assert_eq!(server.requests().len(), usize::from(request_expected), "{id}");
        // The bytes on the wire are the request body the TS send sent.
        let body = server.requests().first().map(|request| String::from_utf8(request.body.clone()).unwrap());
        assert_eq!(body.as_deref(), expected["body"].as_str(), "{id}");
        assert_eq!(harness.evidence(&ticket).dispatch, if request_expected { DispatchState::Issued } else { DispatchState::None }, "{id}");
        let to = now_millis();
        let effects = &expected["sendEffects"];
        assert_eq!(harness.store.read_root(None).unwrap().value["statics"], effects["statics"]["after"], "{id}");
        let interaction = harness.store.read_character("character", None).unwrap().unwrap().value["lastInteraction"].as_u64();
        assert_eq!(Some(interaction.is_some_and(|time| time >= from && time <= to)), effects["lastInteraction"]["afterWithinSend"].as_bool(), "{id}");
        assert_eq!(harness.conversation().get("lastMemory").cloned().unwrap_or(Value::Null), effects["lastMemory"]["after"], "{id}");
        let messages = harness.messages();
        let output = if outcome == "success" { output_observation(messages.last().unwrap(), from, to) } else { Value::Null };
        assert_eq!(messages.len(), stored + usize::from(outcome == "success"), "{id}");
        assert_eq!(output, effects["output"], "{id}");
        // The start trigger's writes, which the owner stores with the request or with the failure.
        if case["observeTriggers"] == true {
            let (conversation, observation) = (harness.conversation(), &expected["triggerObservation"]);
            assert_eq!(conversation["scriptstate"], observation["storedScriptstate"], "{id}");
            assert_eq!(conversation["note"], observation["storedNote"], "{id}");
            if case["observeRecords"] == true {
                let reopened = PersistentStore::open(harness.directory.path()).unwrap();
                let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
                let root = reopened.read_root(None).unwrap().value;
                let character = reopened.read_character("character", None).unwrap().unwrap().value;
                let mut records = json!({"character": {}});
                for field in ["desc", "globalLore", "replaceGlobalNote", "name", "firstMessage", "backgroundHTML"] {
                    if let Some(value) = character.get(field) { records["character"][field] = value.clone(); }
                }
                let (selected, _) = super::inputs::selected_persona(&root, &conversation);
                if let Some(value) = selected.unwrap().get("personaPrompt") { records["personaPrompt"] = value.clone(); }
                if let Some(value) = conversation.get("localLore") { records["localLore"] = value.clone(); }
                assert_eq!(records, observation["storedRecords"], "{id}: storedRecords (windowed={windowed})");
                record_rows.push((id, windowed));
            }
        }
    }
    record_rows.sort_unstable();
    assert_eq!(record_rows, [("lua-record-writes", false), ("lua-record-writes", true),
        ("trigger-record-writes", false), ("trigger-record-writes", true)]);
    // Every other trigger row the route runs, through the owner: the scriptstate and author note it stores are the
    // ones TS stored. `trigger-random-cbs-order` draws `Math.random()` at the reservation, which this run does not pin;
    // `matches_real_typescript_ollama_oracle` compares it under the recorded draws.
    let recorded: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/prompt/ollama-text.expected.json")).unwrap();
    let mut compared = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        if case["observeTriggers"] != true || id == "trigger-random-cbs-order" { continue; }
        let expected = oracle["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
        let content = case.get("responseContent").map_or_else(|| json!("Synthetic trigger response.").to_string(), Value::to_string);
        let server = serve(vec![reply(&content, None)]).await;
        let mut database = expected["database"].clone();
        database["ollamaURL"] = json!(server.origin);
        let mut harness = setup_database(database);
        let host = recorded["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"].get("host").cloned();
        harness.intent.host = host.map(|host| serde_json::from_value(host).unwrap());
        let original = harness.messages();
        let ready = harness.ready().await;
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed, "{id}");
        let (conversation, observation) = (harness.conversation(), &expected["triggerObservation"]);
        assert_eq!(conversation["scriptstate"], observation["storedScriptstate"], "{id}");
        assert_eq!(conversation["note"], observation["storedNote"], "{id}");
        // The history the start trigger left, with the output row after it.
        let messages = harness.messages();
        crate::persistent_store::generation::preparation_tests::assert_stored_rows(&messages[..messages.len() - 1],
            &observation["storedMessages"], &original, id);
        if id == "trigger-setvar-values" {
            // The reply reads the stored variables: native CBS reads a stored array or object as empty text (as in
            // `cbs-stored-shapes`), and the infinities are stored as null, as TS's next save stores them. TS's reply read
            // the values it still held in memory.
            assert_eq!(case["expectedOutput"], "1.5|false|null|-Infinity|1.5|false|null|2,x|[object Object]|0|[object Object]");
            assert_eq!(messages.last().unwrap()["data"], "1.5|false|null|null|1.5|false|null|||0|", "{id}");
        } else if case.get("responseContent").is_some() {
            assert_eq!(messages.last().unwrap()["data"], case["expectedOutput"], "{id}");
        }
        if id == "lua-edit-request-listener" || id.starts_with("lua-module-")
            || matches!(id, "trigger-decline-module-trigger" | "trigger-module-deselected" | "trigger-command-pipeline"
                | "trigger-decline-command" | "trigger-decline-request-type") {
            let requests = server.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(serde_json::from_slice::<Value>(&requests[0].body).unwrap(),
                serde_json::from_str::<Value>(expected["body"].as_str().unwrap()).unwrap());
        }
        compared += 1;
    }
    assert_eq!(compared, 46);
}

#[tokio::test]
async fn lua_edit_request_writes_once_when_duplicate_prepare_reaches_provider_failure() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    assert_request_writes_once("lua-edit-request-listener", json!({"preserve":"value","$requestLength":"10"}),
        10, "Synthetic author note. [lua request]").await;
}

#[tokio::test]
async fn start_trigger_command_pipeline_writes_once_and_feeds_the_reserved_request() {
    assert_request_writes_once("trigger-command-pipeline", json!({"preserve":"value","$hp":"6","$delta":"2","$seen":"6"}),
        11, "6").await;
}

async fn assert_request_writes_once(id: &str, scriptstate: Value, count: usize, last_prompt: &str) {
    use crate::persistent_store::generation::preparation_tests::{database, recorded_host};
    let fixture = text_fixture();
    let case = fixture["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap();
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, Reply::Respond {
        status: "500 Internal Server Error", body: br#"{"error":"Synthetic Lua request failure."}"#.to_vec(),
    })]).await;
    let mut root = database(case);
    root["ollamaURL"] = json!(server.origin);
    let mut harness = setup_database(root);
    harness.intent.host = recorded_host(case);
    let original = harness.conversation();
    let original_revision = harness.store.revision().unwrap();
    let ticket = harness.reserve();
    assert_eq!(harness.conversation(), original);
    assert_eq!(harness.store.revision().unwrap(), original_revision);
    assert!(server.requests().is_empty());

    let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    let written = harness.conversation();
    assert_eq!(written["scriptstate"], scriptstate, "{id}");
    assert_eq!(written["message"], original["message"]);
    let effects = journal_effect_receipts(&harness.store, &ticket);
    assert!(!effects.is_empty());
    let revision_after_prepare = harness.store.revision().unwrap();
    assert!(revision_after_prepare > original_revision);
    let task = harness.execute(ready);
    server.seen().await;
    assert!(matches!(harness.prepare(&ticket).await.unwrap(),
        ReadyPreparation::Existing(status) if status.phase == Phase::Running));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let outbound: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let messages = outbound["messages"].as_array().unwrap();
    assert_eq!(messages.len(), count, "{id}");
    assert_eq!(messages.last().unwrap()["content"], last_prompt, "{id}");
    release.notify_one();
    assert_eq!(phase(&finish(task).await), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).output, OutputState::None);
    assert!(matches!(harness.prepare(&ticket).await.unwrap(),
        ReadyPreparation::Existing(status) if status.phase == Phase::Failed));
    assert_eq!(journal_effect_receipts(&harness.store, &ticket), effects);
    assert_eq!(harness.store.revision().unwrap(), revision_after_prepare);
    assert_eq!(harness.conversation(), written);
    assert_eq!(server.requests().len(), 1);
}

// The start trigger's message edits run through the owner: the stored history is the one TS stored (the Send oracle's
// `storedMessages`), the output row follows it, and the edits are part of the send's evidence.
#[tokio::test]
async fn start_trigger_message_edits_store_the_rows_typescript_stored() {
    use crate::persistent_store::generation::preparation_tests::{assert_stored_rows, database, recorded_host};
    let mut impersonated = vec![
        json!({"chatId":"message-a","data":" First question. ","futureMessage":{"preserve":true},"role":"user"}),
        json!({"chatId":"message-b","data":"<Thoughts>Previous hidden thought.</Thoughts> First answer. ","role":"char"}),
        json!({"chatId":"message-c","data":" Second question. ","role":"user"})];
    impersonated.extend([json!({"data":"Impersonated user Synthetic character.","role":"user","chatId":"appended-1"}),
        json!({"data":"Impersonated reply.","role":"char","chatId":"appended-2"})]);
    let pinned = [
        ("trigger-modifychat", json!([{"chatId":"message-a","data":"Edited first question.","futureMessage":{"preserve":true},"role":"user"},
            {"chatId":"message-b","data":"Edited answer Synthetic character.","role":"char"},
            {"role":"user","data":" Second question. ","chatId":"message-c"}])),
        ("trigger-cutchat", json!([{"role":"user","data":"Kept third.","chatId":"cut-c"},{"role":"char","data":"Kept fourth.","chatId":"cut-d"},
            {"role":"user","data":"Kept fifth.","chatId":"cut-e"}])),
        ("trigger-cutchat-allbefore", json!([{"role":"char","data":"Hidden answer.","chatId":"reset-b"},
            {"role":"char","data":"Reset.","chatId":"reset-r","disabled":"allBefore"},{"role":"user","data":"Visible question.","chatId":"reset-c"}])),
        ("trigger-impersonate", Value::Array(impersonated)),
    ];
    let fixture = text_fixture();
    for (id, rows) in pinned {
        let case = fixture["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap();
        assert_eq!(case["triggerEditsMessages"], true, "{id}");
        let server = serve(vec![reply(&case["responseContent"].to_string(), None)]).await;
        let mut root = database(case);
        root["ollamaURL"] = json!(server.origin);
        let mut harness = setup_database(root);
        harness.intent.host = recorded_host(case);
        let original = harness.messages();
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed, "{id}");
        let messages = harness.messages();
        assert_stored_rows(&messages[..messages.len() - 1], &rows, &original, id);
        let output = messages.last().unwrap();
        let status = harness.store.generation_status(&ticket).unwrap();
        assert_eq!((&output["data"], output["chatId"].as_str()), (&case["expectedOutput"], Some(status.message_id.as_str())), "{id}");
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        assert!(evidence.affected_unit_keys.iter().any(|key| key == r#"["messages","character","conversation"]"#), "{id}");
        assert_eq!(server.requests().len(), 1, "{id}");
    }
}


// A start trigger that sets `stopSending`, itself or through `runtrigger`, ends the send as TS ends it: its writes are
// stored (the Send oracle's `trigger-stop` values and the trigger crate oracle's nested runs), no request leaves, and the
// send reports Cancelled with no error, dispatch, output or cancel reason, which the TS route returns as not completed.
#[tokio::test]
async fn a_stopping_start_trigger_stores_its_writes_and_ends_cancelled_without_a_request() {
    use crate::persistent_store::generation::preparation_tests::database;
    let fixture = text_fixture();
    let mut stop = fixture["effects"].as_array().unwrap().iter().find(|case| case["id"] == "trigger-stop").unwrap().clone();
    stop["messages"] = fixture["effectMessages"].clone();
    let manual = |name: &str, effect: Value| json!({"comment":name,"type":"manual","conditions":[],"effect":[effect]});
    let set = |name: &str| json!({"type":"v2SetVar","operator":"=","var":name,"valueType":"value","value":"ran","indent":0});
    // `runtrigger-stop-propagates` and `v1-stop-and-runtrigger` of `tests/fixtures/rust-core/triggers/run.cases.json`.
    let nested = json!({"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"v2RunTrigger","target":"sub","indent":0}]},
        manual("sub", json!({"type":"v2StopPromptSending","indent":0}))]});
    let v1 = json!({"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"stop"},{"type":"runtrigger","value":"sub"},
        {"type":"runtrigger","value":"{{getvar::name}}"}]}, manual("sub", set("sub")), manual("{{getvar::name}}", set("literal"))]});
    let cases = [
        ("trigger-stop", stop, json!({"$afterStop":"still-runs","$stopped":"true","preserve":"value"})),
        ("runtrigger-stop-propagates", json!({"messages":fixture["effectMessages"],"character":nested}), json!({"preserve":"value"})),
        ("v1-stop-and-runtrigger", json!({"messages":fixture["effectMessages"],"character":v1}), json!({"$literal":"ran","$sub":"ran","preserve":"value"})),
    ];
    for (id, case, scriptstate) in cases {
        let server = serve(Vec::new()).await;
        let mut root = database(&case);
        root["ollamaURL"] = json!(server.origin);
        let mut harness = setup_database(root);
        let (before, rows) = (harness.conversation(), harness.messages().len());
        let ticket = harness.reserve();
        let ReadyPreparation::Existing(status) = harness.prepare(&ticket).await.unwrap() else { panic!("{id}") };
        assert_eq!((status.phase, status.preparation_error, status.pending_commit), (Phase::Cancelled, None, false), "{id}");
        let evidence = harness.evidence(&ticket);
        assert_eq!((evidence.dispatch, evidence.output, evidence.cancel_decision, evidence.failure), (DispatchState::None, OutputState::None, None, None), "{id}");
        assert!(server.requests().is_empty(), "{id}");
        let conversation = harness.conversation();
        assert_eq!((&conversation["scriptstate"], &conversation["note"], &conversation["lastMemory"]),
            (&scriptstate, &before["note"], &before["lastMemory"]), "{id}");
        assert_eq!(harness.messages().len(), rows, "{id}");
        // The written variables are the send's evidence, which the TS route adopts.
        let keys = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap().affected_unit_keys;
        assert_eq!(keys.iter().any(|key| key == r#"["conversation","character","conversation","scriptstate"]"#), scriptstate != before["scriptstate"], "{id}");
    }
}

#[tokio::test]
async fn abandoned_quarantined_offer_reports_stale_without_losing_pending_evidence() {
    for uncertain in [false, true] {
        let server = serve(vec![reply(r#""Synthetic uncertain output.""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        harness.output_faults(vec![None, Some(Fault::InterruptedOffer), Some(Fault::Unavailable)]);
        assert!(finish(harness.execute(ready)).await.result.is_err());
        if uncertain {
            let stage = harness.store.replace_begin().unwrap();
            harness.store.replace_put_root(&stage.staging_id, &json!({"syntheticReplacement":true})).unwrap();
            harness.store.replace_put_presets(&stage.staging_id, &[]).unwrap();
            harness.store.replace_commit(&stage.staging_id, Some(harness.store.revision().unwrap())).unwrap();
        } else {
            switch_binding(&mut harness.store);
        }
        let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
        assert_eq!((status.phase.clone(), status.pending_commit), (Phase::Stale, uncertain));
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap(), status);
        assert_eq!(service::active_generations(&harness.store).unwrap().iter().any(|entry| entry.ticket == ticket), uncertain);
        if uncertain { assert_eq!(harness.store.read_root(None).unwrap().value["syntheticReplacement"], true); }
        else { assert_eq!(harness.messages().len(), 3); }
        assert_eq!(server.requests().len(), 1);
    }
}

fn output_rule(pattern: &str, replacement: &str) -> Value {
    json!({"type":"editoutput", "in":pattern, "out":replacement})
}

fn output_host(excluded: bool) -> super::cbs::HostCapture {
    use super::cbs::HostCapture;
    let now = now_millis() as i64;
    HostCapture::new(vec![(now - 86_400_000, 0)], now + 86_400_000)
        .with_regex_excluded(excluded)
}

// What a page captures for the CBS of a reply, model metadata included.
fn page_cbs() -> crate::cbs_records::CbsHost {
    crate::cbs_records::CbsHost {
        screen_width: 390, screen_height: 844, app_version: "2.1.3".into(), language: "en".into(), browser_language: "en-US".into(),
        trigger_id: None, locale_formats: None,
    }
}

// What a page captures with every send.
fn page_host() -> super::cbs::HostCapture {
    let mut host = output_host(false);
    host.cbs = Some(page_cbs());
    host
}

fn output_records(store: &PersistentStore) -> Value {
    let character = store.read_character("character", None).unwrap().unwrap().value;
    let conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let root = store.read_root(None).unwrap().value;
    let personas: Vec<_> = root["personas"].as_array().unwrap().iter()
        .map(|persona| json!({"id":persona["id"], "personaPrompt":persona["personaPrompt"]})).collect();
    json!({"desc":character["desc"], "firstMessage":character["firstMessage"], "personas":personas, "localLore":conversation["localLore"]})
}

fn output_harness(origin: &str, case: &Value) -> Harness {
    let fixture = text_fixture();
    let patched = |field: &str| {
        let mut value = fixture[field].clone();
        if let Some(patch) = case[field].as_object() { value.as_object_mut().unwrap().extend(patch.iter().map(|(key, value)| (key.clone(), value.clone()))); }
        value
    };
    let mut database = patched("root");
    let mut character = patched("character");
    let mut conversation = patched("conversation");
    conversation["message"] = case.get("messages").unwrap_or(&fixture["messages"]).clone();
    character["chats"] = if case["second"] == true {
        let mut second = conversation.clone();
        second["id"] = json!("other");
        json!([conversation, second])
    } else { json!([conversation]) };
    database["characters"] = json!([character]);
    database["botPresets"] = json!([with_sub_model(&case["root"], patched("preset"))]);
    database["ollamaURL"] = json!(origin);
    let mut harness = setup_database(database);
    harness.intent.host = Some(output_host(case["startupExclusions"].as_array().is_some_and(|values| values.iter().any(|value| value == "regex"))));
    harness
}

fn response_fixture_sequence(id: &str) -> u64 {
    match id {
        "output-trigger-select-image" | "output-lua-trigger-order" | "output-lua-trigger-windowed-error-prefix"
        | "output-lua-module-listener-selected" | "output-lua-module-trigger-selected" | "output-lua-module-trigger-only"
        | "output-lua-module-deselected" | "output-records-order" | "output-records-failure-prefix" | "output-trigger-nested-calls"
        | "output-trigger-any-mode" => 2,
        _ => 1,
    }
}

#[tokio::test]
async fn editoutput_scripts_store_the_real_typescript_fixture_text_and_receipt() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut cases: Vec<Value> = raw_response_cases().into_iter().chain(raw_output_trigger_cases()).filter_map(|raw| {
        let definition: ResponseCase = serde_json::from_str(raw.get()).unwrap();
        (definition.oracle_scope == "owner-output").then(|| serde_json::from_str(raw.get()).unwrap())
    }).filter(|case: &Value| case["route"] == "success"
        && case.get("midflightVariables").is_none() && case.get("output").is_some()).collect();
    assert_eq!(cases.len(), 34);
    let mut module_only = cases.iter().find(|case| case["id"] == "output-lua-module-trigger-selected").unwrap().clone();
    module_only["id"] = json!("output-lua-module-trigger-only");
    module_only["character"]["triggerscript"] = json!([]);
    module_only["output"] = json!("Parsed module reply. [module-post]");
    cases.push(module_only);
    // Seven named images match; a name past 256 UTF-16 units is dropped and the last five of the rest stay.
    let mut last_five = cases.iter().find(|case| case["id"] == "script-emo").unwrap().clone();
    let long = "L".repeat(257);
    let names = ["One", "Two", "Missing", "Three", "Four", "Five", long.as_str(), "Six"];
    last_five["id"] = json!("script-emo-last-five");
    last_five["character"]["emotionImages"] = names.iter().filter(|name| **name != "Missing")
        .map(|name| json!([name, "assets/emotion.png"])).collect();
    last_five["character"]["customscript"] = names.iter().map(|name| output_rule("smile", &format!("@@emo {name}"))).collect();
    last_five["emotions"] = json!(["Two", "Three", "Four", "Five", "Six"]);
    cases.push(last_five);
    for case in &cases {
        let server = serve(vec![reply(&case["content"].to_string(), None)]).await;
        let mut harness = output_harness(&server.origin, case);
        harness.intent.host.as_mut().unwrap().cbs = Some(page_cbs());
        let notices = Arc::new(Mutex::new(Vec::new()));
        if case["id"] == "output-lua-listener-error-prefix" {
            let observed = Arc::clone(&notices);
            harness.host = harness.host.clone().with_listener_notices(Arc::new(|_| {}),
                Arc::new(move |notice| observed.lock().unwrap().push(notice)), Arc::new(|_| {}));
        }
        let mut ready = harness.ready().await;
        // The response phase starts after the distinct prompt draw. A reset to the preparation tape produces A X.
        if case["id"] == "output-random" {
            assert_eq!(case["random"], json!([0.125, 0.875, 0.375]));
            ready.pin_response_entropy(super::cbs::Entropy::pinned(now_millis() as f64, &[0.875, 0.375]));
        }
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{}: {:?}", case["id"], execution.diagnostic);
        assert_output_row_at(&harness, &ticket, &execution, case["output"].as_str().unwrap(),
            response_fixture_sequence(case["id"].as_str().unwrap()));
        assert_eq!(json!(execution.emotions), case.get("emotions").cloned().unwrap_or(json!([])), "{}", case["id"]);
        if case["id"] == "output-current-chat-write" {
            let reopened = PersistentStore::open(harness.directory.path()).unwrap();
            let saved = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            assert_eq!(saved["scriptstate"], json!({"$mood":"bright","$n":"2","$weather":"sunny","preserve":"value"}));
            assert_eq!(saved, harness.conversation());
        }
        if case["id"] == "output-trigger-conditional-replacement" {
            assert_eq!(harness.conversation()["scriptstate"], json!({"$mood":"calm","preserve":"value","$triggerSaw":case["output"]}));
        }
        if case["id"] == "output-records-order" {
            assert_eq!(output_records(&harness.store), case["records"], "{}", case["id"]);
        }
        if case["id"] == "output-trigger-parsed-reply" {
            let conversation = harness.conversation();
            assert_eq!(conversation["scriptstate"], json!({"$mood":"bright","$requestComparison":"left < right","$parsedFlag":"yes","$triggerSaw":"bright",
                "$triggerNote":"Linked synthesis note.","$triggerComparison":"left < right","preserve":"value"}));
            assert_eq!(conversation["note"], case["conversation"]["note"]);
            assert_eq!(conversation["authorNotePreset"], case["conversation"]["authorNotePreset"]);
        }
        if case["id"] == "output-trigger-v2-regex-tokens" {
            assert_eq!(harness.conversation()["scriptstate"], json!({
                "$mood":"bright", "preserve":"value", "$rawReply":"Title: Hello world", "$title":"Hello world",
                "$matched":"1", "$edited":"Hello friend", "$tokens":"2"
            }), "{}", case["id"]);
        }
        if case["id"] == "output-trigger-v2-regex-errors" {
            assert_eq!(harness.conversation()["scriptstate"], json!({
                "preserve":"value", "$absent":"No match: ", "$invalid":"0", "$unchanged":"Keep me"
            }), "{}", case["id"]);
        }
        if case["id"] == "output-trigger-cbs-forms" {
            let messages = harness.messages();
            let rows = format!("{} seed {}", messages.len() - 1, messages[0]["data"].as_str().unwrap());
            assert_eq!(harness.conversation()["scriptstate"], json!({
                "$mood":"calm", "$name":"picked", "$picked":"seed for Synthetic user", "$rows":rows
            }), "{}", case["id"]);
        }
        if case["id"] == "output-lua-listener-order" {
            assert_eq!(harness.conversation()["scriptstate"], json!({
                "$mood":"bright", "preserve":"value", "$luaSeed":"Provider seed.", "$luaIndex":"3", "$luaLength":"3",
                "$luaSaw":"user: Synthetic composer question.", "$luaParsed":"yes", "$luaTriggerSaw":"Parsed from Lua.",
                "$luaTriggerContext":"user: Synthetic composer question."
            }));
        }
        if case["id"] == "output-lua-listener-error-prefix" {
            assert_eq!(harness.conversation()["scriptstate"], json!({
                "$mood":"bright", "preserve":"value", "$luaBeforeError":"Error seed."
            }));
            assert_eq!(*notices.lock().unwrap(), [crate::native_script::lua_thread::RequestListenerNotice::Error {
                message: "[string \"...\"]:3: Synthetic nonfatal L7 listener".into(), script: Some("Synthetic character".into()) }]);
        }
        if case["id"] == "output-lua-module-trigger-only" {
            assert_eq!(harness.conversation()["scriptstate"], json!({
                "$mood":"bright", "preserve":"value", "$moduleParsed":"yes",
                "$modulePostPrivilege":"nil", "$modulePostSaw":"Parsed module reply."
            }));
            let mut earlier = case["messages"].as_array().unwrap().clone();
            earlier[1]["data"] = json!("Earlier row rewritten by the selected module.");
            assert_eq!(&harness.messages()[..earlier.len()], &earlier[..]);
        }
        assert_eq!(server.requests().len(), 1, "{}", case["id"]);
    }
}

#[tokio::test]
async fn start_and_buffered_output_calculations_read_chat_and_database_globals() {
    let server = serve(vec![reply(r#""Synthetic reply.""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"globalChatVariables":{"bonus":"5","rate":"9"}},
        "conversation":{"GLGlobalVariables":{"rate":"3","bonus":"null"}},
        "character":{"triggerscript":[
            {"type":"start","conditions":[],"effect":[
                {"type":"v2Calculate","expression":"@rate+@bonus","expressionType":"value","outputVar":"subtotal","indent":0}]},
            {"type":"output","conditions":[],"effect":[
                {"type":"v2Calculate","expression":"$subtotal*@rate","expressionType":"value","outputVar":"total","indent":0}]}
        ]}
    }));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let conversation = harness.conversation();
    assert_eq!(conversation["scriptstate"]["$subtotal"], "8");
    assert_eq!(conversation["scriptstate"]["$total"], "24");
}

// A buffered response's Lua waits for `sleep` through the owner at both of its Lua sites, the `editOutput` listener and
// the output trigger: each resumes only once its timer is due, and its edit and writes are stored.
#[tokio::test]
async fn buffered_output_lua_waits_for_sleep_at_the_listener_and_the_output_trigger() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let wait = std::time::Duration::from_millis(400);
    for (site, code, output) in [
        ("listener", r#"listenEdit("editOutput", function(id, value) sleep(id, 400):await() setChatVar(id, "woke", "listener") return value .. " Slept." end)"#,
            "Synthetic reply. Slept."),
        ("trigger", r#"onOutput = async(function(id) sleep(id, 400):await() setChatVar(id, "woke", "trigger") end)"#, "Synthetic reply."),
    ] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""Synthetic reply.""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"triggerscript":[{"comment":"","type":"manual",
            "conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let released = std::time::Instant::now();
        release.notify_one();
        let execution = finish(task).await;
        let waited = released.elapsed();
        assert_eq!(phase(&execution), Phase::Completed, "{site}: {:?}", execution.diagnostic);
        assert!(waited >= wait, "{site}: the response ended {waited:?} after the reply");
        assert_output_row_at(&harness, &ticket, &execution, output, if site == "trigger" { 2 } else { 1 });
        assert_eq!(harness.conversation()["scriptstate"]["$woke"], site);
    }
}

#[tokio::test]
async fn a_buffered_output_trigger_reads_the_name_and_description_its_lua_wrote() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for windowed in [false, true] {
        let mut messages = text_fixture()["messages"].clone();
        if windowed { messages[1]["disabled"] = json!("allBefore"); }
        for (nickname, expected) in [("", "Nova"), ("Skipper", "Skipper")] {
            let server = serve(vec![reply(r#""Synthetic reply.""#, None)]).await;
            let mut harness = output_harness(&server.origin, &json!({"messages":messages,
                "character":{"name":"Aria","nickname":nickname,"desc":"A test character","globalLore":[{"key":"harbor"}],"triggerscript":[
                    {"type":"manual","comment":"","conditions":[],"effect":[
                        {"type":"triggerlua","code":"function onOutput(id) setName(id, 'Nova') setDescription(id, 'New captain') end"}
                    ]},
                    {"type":"output","comment":"","conditions":[],"effect":[
                        {"type":"v2SetVar","operator":"=","var":"seen","valueType":"value","value":"{{char}}: {{description}}","indent":0},
                        {"type":"v2CreateLorebook","nameType":"value","name":"Mira","keyType":"value","key":"k","contentType":"value",
                            "content":"c","insertOrderType":"value","insertOrder":"100","indent":0}
                    ]}
                ]}
            }));
            harness.intent.history_window = windowed.then_some(super::inputs::HistoryWindowRequest { multiplier: 1.0 });
            let ready = harness.ready().await;
            let execution = finish(harness.execute(ready)).await;
            let case = format!("windowed={windowed}, nickname={nickname:?}");
            assert_eq!(phase(&execution), Phase::Completed, "{case}: {:?}", execution.diagnostic);
            let reopened = PersistentStore::open(harness.directory.path()).unwrap();
            let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            let card = reopened.read_character("character", None).unwrap().unwrap().value;
            assert_eq!(chat["message"].as_array().unwrap().last().unwrap()["data"], "Synthetic reply.", "{case}");
            assert_eq!(chat["scriptstate"]["$seen"], format!("{expected}: New captain"), "{case}");
            assert_eq!(card["name"], "Nova", "{case}");
            assert_eq!(card["desc"], "New captain", "{case}");
            assert_eq!(card["globalLore"].as_array().map(|entries| (entries.len(), &entries[0]["key"])), Some((2, &json!("harbor"))), "{case}");
        }
    }
}

#[tokio::test]
async fn buffered_output_lua_keeps_record_writes_when_it_runs_out_of_memory() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let writes = "setDescription(id, 'Kept description.') upsertLocalLoreBook(id, 'entry', 'text', {alwaysActive='true'}) \
        local held = {} while true do held[#held + 1] = string.rep('x', 1000000) .. #held end";
    for (site, code) in [
        ("listener", format!("listenEdit('editOutput', function(id, value) {writes} return value end)")),
        ("trigger", format!("function onOutput(id) {writes} end")),
    ] {
        let server = serve(vec![reply(r#""Synthetic reply.""#, None)]).await;
        // The stored entry lacks texts that the send reads as empty ones.
        let mut harness = output_harness(&server.origin, &json!({"character":{"triggerscript":[{"comment":"","type":"manual",
            "conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}, "conversation":{"localLore":[{"key":"harbor", "alwaysActive":false}]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{site}: {:?}", execution.diagnostic);
        assert_output_row_at(&harness, &ticket, &execution, "Synthetic reply.", if site == "trigger" { 2 } else { 1 });
        let records = output_records(&harness.store);
        assert_eq!(records["desc"], "Kept description.", "{site}");
        assert_eq!(records["localLore"].as_array().map(|entries| entries.iter().map(|entry| (&entry["comment"], &entry["alwaysActive"]))
            .collect::<Vec<_>>()), Some(vec![(&json!(""), &json!(false)), (&json!("entry"), &json!("true"))]), "{site}");
        assert_eq!(server.requests().len(), 1, "{site}");
    }
}

#[test]
fn scripts_changed_after_dispatch_do_not_lose_the_reply() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for (first, code) in [("triggercode", "synthetic"),
        ("triggerlua", "function onStart(id) setChatVar(id, 'started', 'yes') end"),
        ("triggerlua", "function onOutput(id) setChatRole(id, 0, 'user') end"),
        ("triggerlua", "listenEdit('editOutput', function(id, value) setChatRole(id, 0, 'user') return value end)"),
        ("triggerlua", "listenEdit(kind, function(id, value) return value end)")] {
        let mut harness = output_harness("http://127.0.0.1:9", &json!({"character":{"triggerscript":[
            {"comment":"","type":"manual","conditions":[],"effect":[{"type":first,"code":code}]}]}}));
        let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
        let admitted = super::prepare::admit_response(&snapshot).map(|_| ());
        assert!(admitted.is_ok(), "{code}: {admitted:?}");
    }
    // A writer added after dispatch does not lose the reply's scripts. Its write of a unit that is not reserved fails.
    let mut harness = output_harness("http://127.0.0.1:9", &json!({"character":{"triggerscript":[
        {"comment":"","type":"output","conditions":[],"effect":[{"type":"v2SetCharacterDesc","valueType":"value","value":"reply","indent":0}]}
    ]}}));
    let mut snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    snapshot.record_units = Some(vec![super::preparation_effects::RecordUnit::Character("desc")]);
    assert!(super::prepare::admit_response(&snapshot).is_ok());
    snapshot.record_units = Some(vec![]);
    assert!(super::prepare::admit_response(&snapshot).is_ok());
}

#[test]
fn response_admission_checks_both_stream_modes_for_automatic_continue() {
    let mut harness = setup("http://127.0.0.1:9", json!({"autoContinueChat":true}), None);
    let mut snapshot = |model: &str| {
        let mut snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
        snapshot.root["doNotChangeSeperateModels"] = json!(true);
        snapshot.root["protectedPresetValues"] = json!({"seperateModelsForAxModels":true,"seperateModels":{"model":model}});
        snapshot
    };
    let ollama = snapshot("ollama-hosted");
    let mut openai = snapshot("reverse_proxy");
    openai.preset["customAPIFormat"] = json!(0);
    assert!(super::prepare::admit_response(&ollama).is_ok());
    assert!(super::prepare::admit_response(&openai).is_ok());
    openai.root["useStreaming"] = json!(true);
    assert!(super::prepare::admit_response(&openai).is_ok());

    let mut mancer = snapshot("mancer");
    mancer.root["useStreaming"] = json!(true);
    assert!(super::prepare::admit_response(&mancer).is_ok());

    mancer.mode = super::inputs::SendMode::Continue { used_continue_tokens: 0 };
    assert!(super::prepare::admit_response(&mancer).is_ok());
    mancer.streaming = Some(false);
    assert!(super::prepare::admit_response(&mancer).is_ok());
}

#[tokio::test]
async fn editoutput_commits_a_write_assembled_by_the_reply() {
    // Only the response supplies the remainder of this CBS write. The configured replacement is a literal brace.
    let server = serve(vec![reply(r#""{setvar::mood::bright}}bright""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("^", "{")]}}));
    let ready = harness.ready().await;
    let revision = harness.store.revision().unwrap();
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    assert_output_row(&harness, &ticket, &execution, "bright");
    assert_eq!(harness.conversation()["scriptstate"]["$mood"], "bright");
    assert_eq!(harness.store.revision().unwrap(), revision + 1);
    assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Completed);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn editoutput_limits_bound_the_transformed_bytes_and_nontext_keeps_policy_a() {
    for (raw, replacement, expected) in [("x", "éé", Some("éé")), ("x", "ééé", Some("x")), ("xxxxxx", "ééé", None)] {
        let server = serve(vec![reply(&json!(raw).to_string(), None)]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("^x+$", replacement)]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let mut limits = OwnerLimits::production();
        limits.transport.max_output_bytes = 5;
        let execution = finish(harness.execute_with(ready, limits)).await;
        if expected == Some(replacement) {
            assert_eq!(phase(&execution), Phase::Completed);
        } else {
            assert_eq!(phase(&execution), Phase::Failed);
            let reason = if expected.is_some() { failure("limit", Some("output-bytes"), Some("output")) }
                else { failure("limit", Some("formatted-output-bytes"), Some("body")) };
            assert_eq!(harness.evidence(&ticket).failure, reason);
        }
        if let Some(text) = expected {
            assert_output_row(&harness, &ticket, &execution, text);
        } else {
            assert_eq!(harness.messages().len(), harness.message_count);
            assert!(execution.output.is_none());
        }
        assert_eq!(server.requests().len(), 1);
    }
    let server = serve(vec![reply(r#"[" alpha ",null,7,["nested","tail"]]"#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("alpha", "SCRIPT RAN")]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("type", Some("trim"), Some("output")));
    assert_output_row(&harness, &ticket, &execution, "alpha ,,7,nested,tail");
    assert_eq!(server.requests().len(), 1);
    // Escaping calls `text.replace`, which fails on the same reply before anything is stored.
    let server = serve(vec![reply(r#"[" alpha ",null,7,["nested","tail"]]"#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"escapeOutput":true}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("type", Some("replace"), Some("request")));
    assert_eq!(harness.messages().len(), harness.message_count);
    assert!(execution.output.is_none());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
#[ignore = "requires the real TypeScript owner response oracle output"]
async fn editoutput_owner_matches_fresh_typescript_response_oracle() {
    use super::host_port::{HostExchange, HostPort};
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    type RawObject = std::collections::BTreeMap<String, Box<RawValue>>;
    let path = std::env::var_os("RISUNEST_OLLAMA_OWNER_RESPONSE_ORACLE").expect("synthetic TS owner response oracle path");
    let oracle: RawObject = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(serde_json::from_str::<bool>(oracle["complete"].get()).unwrap());
    let hashes: std::collections::BTreeMap<String, String> = serde_json::from_str(oracle["sourceHashes"].get()).unwrap();
    for (name, source) in [
        ("tests/fixtures/native-generation/ollama-owner-response.json", include_bytes!("../../../tests/fixtures/native-generation/ollama-owner-response.json").as_slice()),
        ("tests/fixtures/native-generation/ollama-owner-output-triggers.json", include_bytes!("../../../tests/fixtures/native-generation/ollama-owner-output-triggers.json").as_slice()),
        ("tests/fixtures/native-generation/ollama-text.json", include_bytes!("../../../tests/fixtures/native-generation/ollama-text.json").as_slice()),
        ("tests/fixtures/native-generation/ollama-owner-window-response.json", include_bytes!("../../../tests/fixtures/native-generation/ollama-owner-window-response.json").as_slice()),
        ("tests/fixtures/native-generation/ollama-owner-presend-window.json", include_bytes!("../../../tests/fixtures/native-generation/ollama-owner-presend-window.json").as_slice()),
        ("benchmarks/generation-send/ollama-owner-response-oracle.test.ts", include_bytes!("../../../benchmarks/generation-send/ollama-owner-response-oracle.test.ts").as_slice()),
    ] { assert_eq!(hashes[name], hex::encode(Sha256::digest(source)), "{name}"); }
    let mut raw_definitions = raw_response_cases();
    raw_definitions.extend(raw_output_trigger_cases());
    raw_definitions.push(serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-owner-window-response.json")).unwrap());
    raw_definitions.push(serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-owner-presend-window.json")).unwrap());
    let definitions: Vec<ResponseCase> = raw_definitions.into_iter().map(|raw| serde_json::from_str(raw.get()).unwrap()).collect();
    let scoped: Vec<_> = definitions.iter().filter(|case| case.oracle_scope == "owner-output").map(|case| case.id.as_str()).collect();
    assert_eq!(scoped.len(), 44);
    let recorded: Vec<Box<RawValue>> = serde_json::from_str(oracle["cases"].get()).unwrap();
    assert_eq!(recorded.len(), definitions.len());
    let mut ids = Vec::new();
    let mut compared = 0;
    for raw in recorded {
        let fields: RawObject = serde_json::from_str(raw.get()).unwrap();
        let id: String = serde_json::from_str(fields["id"].get()).unwrap();
        ids.push(id.clone());
        if !scoped.contains(&id.as_str()) { continue; }
        let expected: Value = serde_json::from_str(raw.get()).unwrap();
        let case = definitions.iter().find(|case| case.id == id).unwrap();
        let post_parser_lua = case.id.starts_with("output-lua-trigger-") || case.id == "output-lua-module-trigger-selected";
        let records = case.id.starts_with("output-records-");
        let supplemental = records || case.id.starts_with("output-trigger-") || case.id.starts_with("output-lua-listener-")
            || case.id.starts_with("output-lua-module-") || post_parser_lua;
        let observed = &expected["observations"];
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(case.content.get(), None))]).await;
        let mut database = observed["database"].clone();
        database["ollamaURL"] = json!(server.origin);
        let mut harness = setup_database(database);
        harness.intent.host = Some(output_host(case.id == "output-excluded"));
        harness.intent.host.as_mut().unwrap().cbs = Some(page_cbs());
        let page = (case.id == "output-trigger-select-image").then(|| {
            harness.intent.host.as_mut().unwrap().page_calls = true;
            Arc::new(HostPort::for_page(Arc::default()))
        });
        let trigger_notices = Arc::new(Mutex::new(Vec::new()));
        if post_parser_lua {
            let notices = Arc::clone(&trigger_notices);
            harness.host = harness.host.clone().with_listener_notices(Arc::new(|_| {}), Arc::new(|_| {}),
                Arc::new(move |notice| notices.lock().unwrap().push(notice)));
        }
        if case.history_window {
            harness.intent.history_window = Some(super::inputs::HistoryWindowRequest { multiplier: 1.0 });
        }
        let before = harness.conversation();
        let mut ready = harness.ready().await;
        if let Some(port) = &page { ready.attach_host_port(|| Some(port.clone())); }
        let draws: Vec<_> = observed["random"]["responseDraws"].as_array().unwrap().iter().map(|draw| draw.as_f64().unwrap()).collect();
        ready.pin_response_entropy(super::cbs::Entropy::pinned(now_millis() as f64, &draws));
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if records {
            assert_eq!(output_records(&harness.store), observed["beforeProviderReply"]["records"], "{} before reply", case.id);
        }
        if let Some(held) = observed.get("beforeProviderReply") {
            assert_eq!(&harness.messages()[..], held["messages"].as_array().unwrap(), "{}", case.id);
            assert_eq!(harness.conversation()["scriptstate"], held["scriptstate"], "{}", case.id);
        } else if supplemental {
            assert_eq!(harness.conversation()["scriptstate"], observed["scriptstate"]["before"]);
            assert_eq!(&harness.messages()[..], observed["before"].as_array().unwrap());
        }
        if observed["midflight"].is_object() {
            let database = &observed["midflight"]["database"];
            let variables = database["characters"][0]["chats"][0]["scriptstate"].clone();
            let defaults = case.midflight_defaults.as_ref().map(|_| json!({
                "characterDefaultVariables":database["characters"][0]["defaultVariables"],
                "presetTemplateDefaultVariables":database["botPresets"][0]["templateDefaultVariables"]
            }));
            commit_output_context_edit(&mut harness, variables, defaults.as_ref());
        }
        let revision = harness.store.revision().unwrap();
        release.notify_one();
        if let Some(port) = page {
            let consumer = uuid::Uuid::new_v4();
            let hosts = observed["outputHosts"].as_array().unwrap();
            assert_eq!(hosts.len(), 2, "{id}");
            for host in hosts {
                let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
                let HostExchange::Call { id: call_id, .. } = call else { panic!("{id}: expected {host}, got {call:?}"); };
                assert_eq!(serde_json::to_value(&call).unwrap()["call"], host["call"], "{id}");
                assert_eq!(harness.conversation()["scriptstate"], host["scriptstate"], "{id}: variables while the page answers");
                let answer = serde_json::from_value(json!({"id":call_id,"index":0,"last":true,
                    "text":json!({"ok":true,"value":host["value"]}).to_string()})).unwrap();
                let next = port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap();
                assert!(matches!(next, HostExchange::Idle), "{id}: {next:?}");
            }
        }
        let execution = finish(task).await;
        let persisted = observed["afterExplicitFlush"]["messages"].as_array().unwrap();
        let (reply, older_rows) = persisted.split_last().unwrap();
        let expected_phase = if case.route == "trigger-error" { Phase::Failed } else { Phase::Completed };
        assert_eq!(phase(&execution), expected_phase, "{}: {:?}", case.id, execution.diagnostic);
        if case.route == "trigger-error" {
            assert_eq!(harness.evidence(&ticket).failure, failure("invalid", Some("trigger-extract-null"), Some("output")));
        }
        let sequence = response_fixture_sequence(&case.id);
        assert_output_row_at(&harness, &ticket, &execution, reply["data"].as_str().unwrap(), sequence);
        assert_eq!(json!(execution.emotions), observed["emotions"], "{}", case.id);
        assert_eq!(&harness.messages()[..older_rows.len()], older_rows, "{}", case.id);
        assert_eq!(harness.conversation()["scriptstate"], observed["scriptstate"]["after"], "{}", case.id);
        if post_parser_lua {
            let notices = trigger_notices.lock().unwrap();
            let expected = &observed["postParserLua"]["notice"];
            let message = notices.first().map(|notice| match notice {
                crate::native_script::lua_thread::RequestListenerNotice::Error { message, .. } => message,
                notice => panic!("{}: {notice:?}", case.id),
            });
            assert_eq!(message.map(String::as_str), expected["message"].as_str(), "{}", case.id);
            assert!(notices.len() <= 1, "{}: {notices:?}", case.id);
        }
        if case.id == "output-trigger-parsed-reply" {
            let after = harness.conversation();
            assert_eq!(after["note"], before["note"]);
            assert_eq!(after["authorNotePreset"], before["authorNotePreset"]);
        }
        // Each page call stores the variables released before it. The first choice keeps its sequence through these commits.
        // So does each of the two `sleep` calls of the nested scripts, after the row and before the final text.
        let sleeps = if case.id == "output-trigger-nested-calls" { 2 } else { 0 };
        let commits = observed["outputHosts"].as_array().map_or(sequence as i64 + sleeps, |hosts| hosts.len() as i64 + 1);
        let final_revision = revision + commits;
        assert_eq!(harness.store.revision().unwrap(), final_revision, "{}", case.id);
        assert_eq!(execution.output.as_ref().unwrap().receipt_revision, final_revision, "{}", case.id);
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected_phase);
        assert_eq!(reopened.revision().unwrap(), final_revision);
        if records {
            assert_eq!(output_records(&reopened), observed["afterExplicitFlush"]["records"], "{} after reload", case.id);
        }
        assert_eq!(reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value, harness.conversation());
        assert_eq!(server.requests().len(), 1, "{}", case.id);
        if supplemental || case.history_window {
            let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
            if supplemental {
                assert_eq!(request, observed["request"]["body"], "{}: supplemental response request", case.id);
            } else {
                assert_eq!(request["messages"], observed["request"]["body"]["messages"], "windowed request messages");
            }
        }
        compared += 1;
    }
    assert_eq!(ids, definitions.iter().map(|case| case.id.clone()).collect::<Vec<_>>());
    assert_eq!(compared, 44);
}

#[test]
fn response_updates_the_shared_cbs_history_once() {
    use risunest_ir::{clock::Fixed, stage::{Step, TextContext, TextProcessor}, Text, Value as Ir};
    use risunest_prompt::response::{PassPolicy, Reply, ResponseInput, ResponseOutcome, ResponseSettings, ResponseStage, ResponseStages};

    let mut harness = output_harness("http://127.0.0.1:9", &json!({}));
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    let budget = super::ollama_decode::tests::budget(&super::ollama_decode::Cancellation::new());
    let input = |source| Text::from_str(source, &budget).unwrap();
    for (source, reply) in [("buffered", Reply::Success(input("Visible reply."))), ("empty stream", Reply::EmptyStream)] {
        let (evaluation, _) = super::prepare::admit_response(&snapshot).unwrap();
        let (mut text, scripts) = super::prepare::output_scripts(&snapshot, &evaluation, &budget, &super::cbs::Draws::Fresh)
            .unwrap().for_response();
        let mut stage = ResponseStage::new(ResponseInput {
            character: evaluation.input.character, conversation: evaluation.input.conversation, history_start: 0, module_triggers: Vec::new(),
            reply, continue_generation: false, generation_id: input("synthetic-reply"),
            saying: input("character"), generation_info: Ir::Undefined, prompt_info: Ir::Undefined, finish_reasons: Vec::new(),
            settings: ResponseSettings::default(),
        }, ResponseStages { pass: PassPolicy::Defer, text: Box::new(text.clone()), scripts: Box::new(scripts),
            triggers: None, clock: Box::new(Fixed(0.0)) });
        let result = stage.start(&budget).unwrap();
        assert!(matches!(result, Step::Done(ResponseOutcome::Applied(_))));
        let index = text.process(&input("{{lastmessageid}}"), &TextContext::default(), &budget).unwrap().text;
        assert_eq!(index.as_unicode().unwrap(), snapshot.history.messages.len().to_string(), "{source}");
    }
}

#[tokio::test]
async fn editoutput_draws_are_fresh_and_unicode_named_captures_keep_their_values() {
    // Each `{{random}}` of the reply and of the output script draws a fresh number in this real owner send.
    let server = serve(vec![reply(r#""{{random}} {{random}}""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("$", " {{random}} ")]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let data = harness.messages().last().unwrap()["data"].as_str().unwrap().to_owned();
    let draws: Vec<f64> = data.split_whitespace().map(|value| value.parse::<f64>().unwrap()).collect();
    assert_eq!(draws.len(), 3);
    assert!(draws.iter().all(|draw| (0.0..1.0).contains(draw)));
    assert!(data.ends_with(' '), "script whitespace is not trimmed again");
    assert_output_row(&harness, &ticket, &execution, &data);
    assert_eq!(server.requests().len(), 1);

    let server = serve(vec![reply(r#""aéz""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[
        {"type":"editoutput","in":"(?<word>é)","out":"[$<word>]","flag":"gu","ableFlag":true},
        {"type":"editoutput","in":"\\p{Ll}","out":"U","flag":"gu","ableFlag":true}
    ]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    assert_output_row(&harness, &ticket, &execution, "U[U]U");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn editoutput_reads_response_time_variables() {
    for (value, expected) in [("new", "new"), ("{{char}}", "Synthetic character")] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"conversation":{"scriptstate":{"$mood":"old","preserve":"value"}},
            "character":{"customscript":[output_rule("seed", "{{getvar::mood}}")]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let variables = json!({"$mood":value,"preserve":"value"});
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: variables.clone() }]), ..Default::default() });
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(harness.conversation()["scriptstate"], variables);
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, expected);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn output_scripts_count_with_the_model_and_provider_selected_during_the_request() {
    use super::cbs::{PluginCapture, PluginProvider};
    #[derive(Debug)]
    enum Delivery { Buffered, TerminalOnly, Preview, Repeat, Listener }
    use Delivery::*;
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let tokenize = json!([{"type":"output","conditions":[],"effect":[
        {"type":"v2Tokenize","value":"Hello friend","valueType":"value","outputVar":"tokens","indent":0}
    ]}]);
    let lua = |code: &str| json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
    let count = "setChatVar(id, 'tokens', tostring(getTokens(id, 'Hello friend'):await()))";
    let output = lua(&format!("onOutput = async(function(id) {count} end)"));
    let commented = lua(&format!("-- listenEdit('editOutput', function(id, s) return s end)\nonOutput = async(function(id) {count} end)"));
    let request = lua(&format!("listenEdit('editRequest', function(id, data) {count} return data end)"));
    let listener = lua("listenEdit('editOutput', function(id, s) return s .. getTokens(id, 'Hello friend'):await() end)");
    let empty = json!([]);
    let rewrite = lua("listenEdit('editOutput', function(id, s) return (s:gsub('^Raw', 'Paid')) end)");
    let provider = |name: &str| PluginProvider { name: name.into(), registered: true, tokenizer: Some("custom".into()), model: None };
    // A provider the page did not capture counts as one without options.
    for (delivery, selected, triggers, module, tokens, text, sequence) in [
        (Buffered, "fixture", &tokenize, None, Some("1"), "Paid reply.", 1),
        (Buffered, "", &tokenize, None, Some("2"), "Paid reply.", 1),
        (Buffered, "other", &tokenize, None, Some("2"), "Paid reply.", 1),
        (Buffered, "listed", &tokenize, None, Some("1"), "Paid reply.", 1),
        (TerminalOnly, "other", &tokenize, None, Some("2"), "Paid reply.", 1),
        (TerminalOnly, "gemini-flash-latest", &tokenize, None, Some("7"), "Paid reply.", 2),
        (Preview, "other", &tokenize, None, Some("2"), "Paid reply.", 1),
        (Preview, "other", &output, None, Some("2"), "Paid reply.", 2),
        (Preview, "other", &empty, Some(&output), Some("2"), "Paid reply.", 2),
        (Repeat, "other", &tokenize, None, Some("2"), "Paid reply.", 1),
        (Repeat, "other", &rewrite, Some(&output), Some("2"), "Paid reply.", 2),
        (Repeat, "other", &rewrite, Some(&commented), Some("2"), "Paid reply.", 2),
        (Repeat, "other", &rewrite, Some(&request), Some("1"), "Paid reply.", 2),
        (Listener, "other", &listener, None, None, "Paid reply.2", 1),
        (Listener, "other", &empty, Some(&listener), None, "Paid reply.2", 2),
    ] {
        let streaming = !matches!(delivery, Buffered);
        let google = selected == "gemini-flash-latest";
        let release = Arc::new(Notify::new());
        let terminal = Arc::new(Notify::new());
        let split = |first: &str, last: &str| Reply::Stream(vec![
            (stream_line(&json!({"message":{"content":first},"done":false})), None),
            (stream_line(&json!({"message":{"content":last},"done":true})), Some(terminal.clone())),
        ]);
        let response = match delivery {
            Buffered => reply(r#""Paid reply.""#, None),
            TerminalOnly => Reply::Stream(vec![(stream_line(&json!({"message":{"content":"Paid reply."},"done":true})), None)]),
            Preview => split("Paid", " reply."),
            Repeat => split("Raw reply.", ""),
            Listener => split("Paid reply.", ""),
        };
        let mut replies = vec![gated(&release, response)];
        if google { replies.extend((0..2).map(|_| Reply::Respond { status: "200 OK", body: br#"{"totalTokens":7}"#.to_vec() })); }
        let server = serve(replies).await;
        let mut root = json!({"useStreaming":streaming,"googleClaudeTokenizing":google,"google":{"accessToken":"synthetic"}});
        let mut character = json!({"triggerscript":triggers});
        if let Some(script) = module {
            root["modules"] = json!([{"id":"selected","trigger":script}]);
            root["enabledModules"] = json!(["selected"]);
        } else if matches!(delivery, Repeat) {
            character["customscript"] = json!([output_rule("^Raw", "Paid")]);
        }
        let mut harness = output_harness(&server.origin, &json!({
            "root":root,
            "preset":{"aiModel":"custom","currentPluginProvider":"fixture",
                "seperateModelsForAxModels":true,"seperateModels":{"model":"ollama-hosted"}},
            "character":character
        }));
        harness.intent.host.as_mut().unwrap().plugins = Some(PluginCapture {
            settled: true, provider: Some(provider("fixture")), tokenizers: vec![provider("listed")], ..Default::default()
        });
        let mut ready = harness.ready().await;
        if google { ready.set_google_count_test_origin(&server.origin); }
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        if selected != "fixture" {
            let mut preset = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
            preset[if google { "aiModel" } else { "currentPluginProvider" }] = json!(selected);
            harness.commit(WorkingSetCommit { replace_presets: Some(vec![preset]), ..Default::default() });
        }
        if matches!(delivery, Preview | Repeat | Listener) {
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            release.notify_one();
            live.read(Some(0), std::time::Duration::from_secs(20), None).await;
            let shown = match delivery { Preview => "Paid", Listener => "Paid reply.2", _ => "Paid reply." };
            assert_eq!(live.newest().as_deref(), Some(shown), "{delivery:?} {triggers} {module:?}");
            terminal.notify_one();
        } else {
            release.notify_one();
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{delivery:?} {selected:?} {triggers} {module:?}: {:?}", execution.diagnostic);
        assert_eq!(harness.conversation()["scriptstate"].get("$tokens").and_then(Value::as_str), tokens, "{delivery:?} {selected:?} {triggers} {module:?}");
        // The reply is stored before an output trigger waits, then again with its result.
        assert_output_row_at(&harness, &ticket, &execution, text, sequence);
        let requests = server.requests();
        let counts = requests.iter().filter(|request| request.path.starts_with("/v1beta/models/gemini-flash-latest:countTokens?key=")).count();
        assert_eq!((requests.len() - counts, counts != 0), (1, google), "{delivery:?} {selected:?} {triggers} {module:?}");
        assert_eq!(serde_json::from_slice::<Value>(&requests[0].body).unwrap()["stream"], streaming, "{delivery:?}");
    }
}

#[tokio::test]
async fn output_tokenize_failure_keeps_the_reply_and_prior_write_without_igp() {
    let server = serve(vec![reply(r#""Paid reply.""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"igpPrompt":"<|im_start|>user\nDescribe {{lastmessage}}<|im_end|>","subModel":"ollama-hosted"},
        "conversation":{"scriptstate":{"$tokens":"previous"}},
        "character":{"triggerscript":[{"type":"output","conditions":[],"effect":[
            {"type":"v2SetVar","operator":"=","var":"step","valueType":"value","value":"before","indent":0},
            {"type":"v2Tokenize","value":"<|endoftext|>","valueType":"value","outputVar":"tokens","indent":0},
            {"type":"v2SetVar","operator":"=","var":"step","valueType":"value","value":"after","indent":0}
        ]}]}
    }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    let expected = failure("tokenizer", Some("disallowed_special_token"), Some("output"));
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(execution.diagnostic.as_ref().map(|diagnostic| &diagnostic.failure), expected.as_ref());
    assert_eq!(harness.evidence(&ticket).failure, expected);
    assert_output_row(&harness, &ticket, &execution, "Paid reply.");
    assert_eq!(harness.conversation()["scriptstate"], json!({"$tokens":"previous","$step":"before"}));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn igp_matches_the_typescript_send_and_commits_only_after_the_final_round() {
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../tests/fixtures/native-generation/igp-prompt.json")).unwrap()).unwrap();
    let history: Value = serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-auto-continue.json")).unwrap();
    let mut messages = history["messages"].as_array().unwrap().clone();
    messages.push(json!({"role":"user","data":history["input"],"chatId":"message-c"}));
    assert_eq!(cases.len(), 6);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let replies = case["replies"].as_array().unwrap();
        let release = Arc::new(Notify::new());
        let mut tape: Vec<_> = replies.iter().map(|text| reply(&text.to_string(), None)).collect();
        match id {
            "failure" => tape.push(Reply::Respond { status: "400 Bad Request", body: br#"{"error":"Synthetic failure"}"#.to_vec() }),
            "stop" => tape.push(Reply::HoldHeaders),
            "success" => tape.push(gated(&release, reply(&case["aux"].to_string(), None))),
            "continue" => tape.push(reply(&case["aux"].to_string(), None)),
            "invalid" | "empty" => {}
            _ => panic!("unknown IGP case: {id}"),
        }
        let server = serve(tape).await;
        let mut harness = setup(&server.origin, json!({"igpPrompt":case["prompt"],"subModel":"ollama-hosted",
            "autoContinueChat":id == "continue","autoContinueMinTokens":0,"notification":true}), Some(json!(messages)));
        let mut ready = harness.ready().await;
        if id == "continue" {
            let parent = ready.ticket().clone();
            let first = finish(harness.execute(ready)).await;
            let Some(super::operation::FollowUp::Continue { used_continue_tokens, .. }) = first.result.unwrap().follow_up
                else { panic!("expected a continuing round"); };
            assert_eq!(server.requests().len(), 1, "IGP must wait for the final round");
            assert_eq!(harness.messages().last().unwrap()["data"], replies[0]);
            harness.intent.mode = super::inputs::SendMode::Continue { used_continue_tokens };
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            let (ticket, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, Some(&parent)).unwrap();
            ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        }
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        if matches!(id, "stop" | "success") {
            while server.requests().len() < 2 { server.seen().await; }
            assert_eq!(harness.messages().last().unwrap()["data"], replies[0]);
            if id == "stop" {
                service::cancel_generation(&mut harness.store, &ticket).unwrap();
            } else {
                // The append lands, but its acknowledgement and the journal update are lost.
                harness.faults(vec![Some(Fault::LoseReply)]);
                release.notify_one();
            }
        }
        let execution = finish(task).await;
        let requests = server.requests().iter().map(|request| serde_json::from_slice::<Value>(&request.body).unwrap()).collect::<Vec<_>>();
        assert_eq!(json!(requests), case["requests"], "{id}");
        assert_eq!(phase(&execution), if id == "invalid" { Phase::Failed } else { Phase::Completed }, "{id}: {execution:?}");
        if id == "invalid" {
            assert_eq!(harness.evidence(&ticket).failure, failure("invalid", Some("igp.chatML"), Some("output")));
        }
        let rows = harness.messages();
        assert_eq!(rows.len(), messages.len() + 1);
        let row = rows.last().unwrap();
        assert_eq!(row["data"], case["stored"], "{id}");
        assert_eq!(row["chatId"], execution.result.as_ref().unwrap().message_id);
        assert_eq!(row["generationInfo"]["generationId"], row["chatId"]);
        let receipt = execution.output.unwrap();
        assert_eq!(receipt.source_sequence, if matches!(id, "success" | "continue") { 2 } else { 1 }, "{id}");
        assert_eq!(receipt.output_hash, risunest_sync_wire::hash(case["stored"].as_str().unwrap().as_bytes()));
        assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt));
    }
}

#[tokio::test]
async fn igp_renderer_loss_keeps_the_primary_receipt_and_never_replays_the_request() {
    let server = serve(vec![reply(r#""Primary.""#, None), Reply::HoldHeaders]).await;
    let mut harness = setup(&server.origin, json!({"igpPrompt":"<|im_start|>user {{lastmessage}}","subModel":"ollama-hosted"}), None);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    while server.requests().len() < 2 { server.seen().await; }
    let first = harness.evidence(&ticket);
    assert_eq!(first.status.phase, Phase::Running);
    assert!(matches!(&first.output, OutputState::Committed(receipt) if receipt.source_sequence == 1));
    let scope = owner::scope(&harness.store).unwrap();
    assert_eq!(owner::signal_live(&scope, &ticket, CancelReason::Lifecycle), owner::Presence::Live);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    for _ in 0..2 {
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Cancelled);
        assert_eq!(harness.evidence(&ticket).output, first.output);
    }
    assert_eq!(harness.messages().last().unwrap()["data"], "Primary.");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn response_rechecks_follow_up_settings_changed_after_dispatch() {
    use super::host_port::HostPort;
    use std::sync::atomic::{AtomicBool, Ordering};
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let settings = [
        (&["root", "autoContinueMinTokens"][..], json!(100), None),
        (&["root", "igpPrompt"][..], json!("Synthetic auxiliary prompt"), Some("igp.chatML")),
        (&["character", "character", "viewScreen"][..], json!("emotion"), None),
        (&["character", "character", "viewScreen"][..], json!("imggen"), Some("viewScreen")),
        (&["character", "character", "escapeOutput"][..], json!(true), None),
    ];
    let search = "onOutput = async(function(id) similarity(id, 'q', {'only'}):await() end)";
    let scripts = [
        // The page the send kept is gone.
        ("listenEdit('editOutput', function(id, s) alertNormal(id, 'late') return s end)", "MiniLM", Some("lost")),
        (search, "MiniLM", Some("lost")),
        // This send never had a page for dialogs. The alert is not shown and nothing waits for it.
        ("listenEdit('editOutput', function(id, s) alertError(id, 'late') return s end)", "MiniLM", None),
        // The send kept no page for a search.
        (search, "nomic", Some("embedding-host")),
        // The custom model has no URL, which raises inside the handler.
        (search, "custom", None),
    ].into_iter().map(|(code, model, refusal)| {
        let triggers = json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        (&["character", "character", "triggerscript"][..], triggers, refusal, Some(model))
    });
    for (path, value, refusal, model) in settings.into_iter().map(|(path, value, refusal)| (path, value, refusal, None)).chain(scripts) {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""{reply} (escaped)""#, None))]).await;
        let mut harness = match model {
            Some(model) => output_harness(&server.origin, &json!({"root":{"hypaModel":model,
                "hypaCustomSettings":{"url":"","model":"synthetic-embedding","key":""}},"character":{"lowLevelAccess":true}})),
            None => setup(&server.origin, json!({}), None),
        };
        let reset = Arc::new(AtomicBool::new(false));
        if model.is_some() {
            let captured = harness.intent.host.as_mut().unwrap();
            captured.page_calls = true;
        }
        if refusal == Some("lost") {
            // Keep a page port at reservation so the late listener also exercises a lost document.
            let initial = json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua",
                "code":"listenEdit('editOutput', function(id, s) alertError(id, 'initial') return s end)"}]}]);
            harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(path).unwrap(), value: initial,
            }]), ..Default::default() });
        }
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        if model.is_some() {
            ready.attach_host_port(|| Some(Arc::new(HostPort::for_page(reset.clone()))));
            let embedding = Arc::new(HostPort::default());
            embedding.close();
            ready.attach_lua_search(Some(harness.access.memory_cache().unwrap()), (model != Some("nomic")).then_some(embedding));
        }
        let task = harness.execute(ready);
        server.seen().await;
        reset.store(true, Ordering::Release);
        let before = harness.messages();
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(path).unwrap(), value: value.clone(),
        }]), ..Default::default() });
        let stored = match path {
            ["root", field] => harness.store.read_root(None).unwrap().value[*field].clone(),
            ["character", id, field] => harness.store.read_character(id, None).unwrap().unwrap().value[*field].clone(),
            _ => unreachable!("response setting fixture path"),
        };
        assert_eq!(stored, value, "{path:?}");
        release.notify_one();
        let execution = finish(task).await;
        let evidence = harness.evidence(&ticket);
        assert_eq!(evidence.dispatch, DispatchState::Issued);
        if let Some(name) = refusal {
            assert_eq!(phase(&execution), Phase::Failed, "{path:?}");
            let category = if name == "lost" { "plugin" } else { "invalid" };
            assert_eq!(evidence.failure, failure(category, Some(name), Some("output")));
            assert_output_row(&harness, &ticket, &execution, "{reply} (escaped)");
            assert_eq!(&harness.messages()[..before.len()], &before);
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Failed);
        } else {
            assert_eq!(phase(&execution), Phase::Completed, "{path:?}");
            // The reply is stored once more after its handler.
            let handler = value.to_string().contains("onOutput");
            assert_output_row_at(&harness, &ticket, &execution, "{reply} (escaped)", if handler { 2 } else { 1 });
            let follow_up = if path == ["root", "autoContinueMinTokens"] {
                let count = crate::native_tokenizer::count_generation_text(
                    risunest_tokenizer::tiktoken::Encoding::Cl100kBase, "{reply} (escaped)").unwrap();
                Some(super::operation::FollowUp::Continue { used_continue_tokens: u64::from(count), unfinished: false })
            } else { None };
            assert_eq!(evidence.status.follow_up, follow_up);
        }
        assert_eq!(server.requests().len(), 1, "{path:?}");
    }
}

#[tokio::test]
async fn multiline_lua_edits_the_first_answer_without_rewriting_its_variants() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"
        listenEdit("editOutput", function(id, value, meta)
            setChatVar(id, "order", getChatVar(id, "order") .. value)
            setChatVar(id, "reset", value == "A" and "changed" or "original")
            if value == "B" then
                local first = getChat(id, meta.index - 1)
                if getChatLength(id) ~= meta.index or first.time <= 0 then return "Missing first answer." end
                setChat(id, 0, getChatData(id, 0) .. " saw " .. cbs("{{lastmessage}}"))
                setChat(id, meta.index - 1, "{{setvar::parsed::yes}}" .. first.data .. " revised")
            end
            return value .. "-Lua"
        end)
        function onOutput(id)
            local index = getChatLength(id) - 1
            setChatVar(id, "order", getChatVar(id, "order") .. ":" .. getChatVar(id, "parsed") .. ":" .. getChatData(id, index))
        end
    "#;
    for plugin in [false, true] {
        let response = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"A"}},
            {"index":1,"message":{"role":"assistant","content":"B"}}]});
        let server = serve(vec![Reply::Respond { status: "200 OK", body: response.to_string().into_bytes() }]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"genTime":2,"openAIKey":"synthetic-key","ttsAutoSpeech":true},"preset":{"aiModel":"gpt-5.5"},
            "messages":[{"role":"user","data":"U","chatId":"message-a"}],"conversation":{"scriptstate":{"$order":"start:","$reset":"original"}},
            "character":{"ttsMode":"webspeech","triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[
                {"type":"triggerlua","code":code}
            ]}]}
        }));
        if plugin { harness = plugin_editoutput::sampled(harness, 1, 0); }
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let sink = spoken.clone();
        harness.host = harness.host.clone().with_speech(Arc::new(move |text: String, streamed: bool| sink.lock().unwrap().push((text, streamed))));
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let ticket = ready.ticket().clone();
        let execution = if plugin {
            plugin_editoutput::replay_multigen(&harness, ready, &[
                json!({"text":"A-Lua","latest":"U","value":"A-Lua!",
                    "scriptstate":{"$order":"start:A","$reset":"changed"}}),
                json!({"text":"B-Lua","latest":"{{setvar::parsed::yes}}A-Lua! revised","value":"B-Lua!","postParserRefresh":true,
                    "previous":"U saw A-Lua!","scriptstate":{"$order":"start:AB","$reset":"original"}}),
            ]).await
        } else { finish(harness.execute(ready)).await };
        assert_eq!(phase(&execution), Phase::Completed, "plugin={plugin}: {execution:?}");
        let receipt = execution.output.unwrap();
        assert_eq!(receipt.source_sequence, 2);
        assert_eq!(harness.evidence(&ticket).output, OutputState::Committed(receipt));
        let (first, second) = if plugin { ("A-Lua!", "B-Lua!") } else { ("A-Lua", "B-Lua") };
        let chat = harness.conversation();
        let rows = chat["message"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["data"], format!("U saw {first}"));
        assert_eq!(rows[1]["data"], format!("{first} revised"));
        assert_eq!(chat["scriptstate"]["$order"], format!("start:AB:yes:{first} revised"));
        assert_eq!(chat["scriptstate"]["$reset"], "original");
        assert_eq!(rows[1]["time"], harness.evidence(&ticket).status.message_time);
        let variants = rows[1]["responseVariants"]["candidates"].as_array().unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["messages"][0]["data"], first);
        assert_eq!(variants[1]["messages"][0]["data"], second);
        assert_eq!(*spoken.lock().unwrap(), [(first.to_owned(), false), (second.to_owned(), false)]);
        assert_eq!(server.requests().len(), 1);
    }
}

// TS speaks every choice, then runs the output trigger, which here edits the reply after its dialog.
#[tokio::test]
async fn a_reply_is_spoken_before_the_output_trigger_that_waits_and_edits_it() {
    use super::host_port::HostPort;
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = "onOutput = async(function(id) setChat(id, -1, alertInput(id, 'Question'):await()) end)";
    for choices in [vec!["Only."], vec!["First.", "Second."]] {
        let body = json!({"choices":choices.iter().enumerate()
            .map(|(index, content)| json!({"index":index,"message":{"role":"assistant","content":content}})).collect::<Vec<_>>()});
        let server = serve(vec![Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() }]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"genTime":choices.len(),"openAIKey":"synthetic-key","ttsAutoSpeech":true},"preset":{"aiModel":"gpt-5.5"},
            "character":{"ttsMode":"webspeech","triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}
        }));
        harness.intent.host.as_mut().unwrap().page_calls = true;
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let sink = spoken.clone();
        harness.host = harness.host.clone().with_speech(Arc::new(move |text: String, streamed: bool| sink.lock().unwrap().push((text, streamed))));
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let id = plugin_editoutput::open_choice_dialog(&port, consumer, "Question").await;
        let expected: Vec<_> = choices.iter().map(|text| ((*text).to_owned(), false)).collect();
        assert_eq!(*spoken.lock().unwrap(), expected);
        assert!(matches!(harness.evidence(&ticket).output, OutputState::Committed(_)), "a status shows what is spoken only with a stored reply");
        plugin_editoutput::answer(&port, consumer, id, r#"{"ok":true,"value":"Edited."}"#).await;
        assert_eq!(phase(&finish(task).await), Phase::Completed);
        assert_eq!(harness.messages().last().unwrap()["data"], "Edited.");
        assert_eq!(*spoken.lock().unwrap(), expected);
    }
}

#[tokio::test]
async fn multiline_same_text_receipt_cannot_acknowledge_a_failed_refresh_before_on_output() {
    use super::host_port::HostPort;
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"
        listenEdit("editOutput", function(id, value)
            if value == "B" then setChatVar(id, "second", alertInput(id, value):await()) end
            return value
        end)
        function onOutput(id) setChat(id, -1, "Incorrectly resumed.") end
    "#;
    let response = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"A"}},
        {"index":1,"message":{"role":"assistant","content":"B"}}]});
    let server = serve(vec![Reply::Respond { status: "200 OK", body: response.to_string().into_bytes() }]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"genTime":2,"openAIKey":"synthetic-key"},"preset":{"aiModel":"gpt-5.5"},
        "character":{"triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}
    }));
    harness.intent.host.as_mut().unwrap().page_calls = true;
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    let ticket = ready.ticket().clone();
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let id = plugin_editoutput::open_choice_dialog(&port, consumer, "B").await;
    let chat = harness.conversation();
    let OutputState::Committed(first) = harness.evidence(&ticket).output else { panic!("missing first choice") };
    assert_eq!(first.source_sequence, 1);
    assert_eq!(first.output_hash, risunest_sync_wire::hash(b"A"));
    assert_eq!(chat["message"][harness.message_count]["data"], "A");
    // B reads the store after its dialog, then adds a variable and variants without changing A's text. Fail that write
    // before it enters the store.
    harness.faults(vec![None, Some(Fault::Unavailable)]);
    assert!(plugin_editoutput::answer(&port, consumer, id, r#"{"ok":true,"value":"second"}"#).await.is_none());
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(harness.evidence(&ticket).failure, failure("store", Some("output-evidence-unavailable"), Some("output")));
    assert_eq!(harness.store.revision().unwrap(), first.receipt_revision);
    assert_eq!(execution.output, Some(first));
    assert_eq!(harness.conversation(), chat);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn multiline_rechecks_lua_edits_after_dispatch() {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // A change to genTime affects the next request. The held one still returns a multiline reply.
    let listener = r#"listenEdit("editOutput", function(id, value)
        setChatVar(id, "seen", value)
        return value .. " Card."
    end)"#;
    let module = json!({"id":"selected","name":"Synthetic module","trigger":[{"type":"start","comment":"","conditions":[],"effect":[
        {"type":"triggerlua","code":r#"listenEdit("editOutput", function(id, value)
            if value == "Second. Card." then
                setChatVar(id, "beforeError", value)
                error("Synthetic nonfatal module listener")
            end
            return value .. " Module."
        end)"#}
    ]}]});
    let trigger = "function onOutput(id) setChatVar(id, 'seen', 'yes') end";
    let built = "listenEdit('edit' .. 'Output', function(id, value) return value .. ' Built.' end)";
    for code in [listener, trigger, built] {
        let release = Arc::new(Notify::new());
        let choices = json!([
            {"index":0,"message":{"role":"assistant","content":"  Paid first.  "}},
            {"index":1,"message":{"role":"assistant","content":"Second."}}
        ]);
        let response = Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() };
        let server = serve(vec![gated(&release, response)]).await;
        let mut root = json!({"genTime":2,"openAIKey":"synthetic-key"});
        if code == listener {
            root["modules"] = json!([module]);
            root["enabledModules"] = json!(["selected"]);
        }
        let mut harness = output_harness(&server.origin, &json!({"root":root,"preset":{"aiModel":"gpt-5.5"}}));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let observed = notices.clone();
        harness.host = harness.host.clone().with_listener_notices(Arc::new(|_| {}),
            Arc::new(move |notice| observed.lock().unwrap().push(notice)), Arc::new(|_| {}));
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let triggers = json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![
            lww::UnitMutation::Set { key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(), value: triggers },
            lww::UnitMutation::Set { key: UnitKey::new(&["root", "genTime"]).unwrap(), value: json!(1) },
        ]), ..Default::default() });
        release.notify_one();
        let execution = finish(task).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(serde_json::from_slice::<Value>(&requests[0].body).unwrap()["n"], 2);
        let rows = harness.messages();
        if code == listener {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.conversation()["scriptstate"]["$seen"], "Second.");
            let row = &rows[harness.message_count];
            assert_eq!(row["data"], "Paid first. Card. Module.");
            assert_eq!(row["responseVariants"]["candidates"][1]["messages"][0]["data"], "Second. Card.");
            assert_eq!(harness.conversation()["scriptstate"]["$beforeError"], "Second. Card.");
            assert_eq!(*notices.lock().unwrap(), [crate::native_script::lua_thread::RequestListenerNotice::Error {
                message: "[string \"...\"]:4: Synthetic nonfatal module listener".into(), script: Some("Synthetic module".into()) }]);
        } else if code == built {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            let row = &rows[harness.message_count];
            assert_eq!(row["data"], "Paid first. Built.");
            assert_eq!(row["responseVariants"]["candidates"][1]["messages"][0]["data"], "Second. Built.");
        } else {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(harness.conversation()["scriptstate"]["$seen"], "yes");
        }
    }
}

#[tokio::test]
async fn plugin_records_changed_after_reservation_do_not_reject_the_captured_send() {
    use super::cbs::PluginCapture;
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""Synthetic response.""#, None))]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let mut host = output_host(false);
    host.plugins = Some(PluginCapture { settled: true, ..Default::default() });
    harness.intent.host = Some(host);
    let ticket = harness.reserve();
    let set_plugin = |harness: &mut Harness, name: &str| {
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["record", "plugins", name]).unwrap(),
            value: json!({"name":name, "enabled":true, "version":"3.0", "script":""}),
        }]), ..Default::default() });
        let root = harness.store.read_root(None).unwrap().value;
        assert!(root["plugins"].as_array().unwrap().iter().any(|plugin| plugin["name"] == name && plugin["enabled"] == true));
    };
    set_plugin(&mut harness, "synthetic-before-preparation");
    let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    let task = harness.execute(ready);
    server.seen().await;
    set_plugin(&mut harness, "synthetic-during-http");
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "Synthetic response.");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn editoutput_uses_the_modules_of_the_response() {
    for change in ["activate", "selected-config", "unselected-config"] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
        let selected = change != "activate";
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"modules":[{"id":"late-module","regex":[output_rule("result", "module")],
                "lorebook":[{"id":"late-module","key":"","alwaysActive":true,"content":"@@keep_activate_after_match\nMODULE_ACTIVE","insertorder":100}]},
                {"id":"unselected","name":"Unselected"}],"enabledModules":if selected {json!(["late-module"])}else{json!([])}},
            "preset":{"moduleIntergration":""},"character":{"loreSettings":{"tokenBudget":1000,"scanDepth":10,"recursiveScanning":false},
                "customscript":[output_rule("seed", "character result")]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        assert_eq!(harness.conversation()["scriptstate"].get("$__internal_ka_late-module").is_some(), selected);
        let effects = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        if change == "activate" {
            let mut preset = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
            preset["moduleIntergration"] = json!("late-module");
            harness.commit(WorkingSetCommit { replace_presets: Some(vec![preset]), ..Default::default() });
        } else {
            let mut modules = harness.store.read_root(None).unwrap().value["modules"].clone();
            if change == "selected-config" { modules[0]["regex"][0]["out"] = json!("changed module"); }
            else { modules[1]["name"] = json!("Changed unrelated module"); }
            harness.commit(WorkingSetCommit { root_mutations: Some(vec![RootMutation::Set { key:"modules".into(), value:modules }]), ..Default::default() });
        }
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{change}: {:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution,
            if change == "selected-config" { "character changed module" } else { "character module" });
        assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), effects);
        assert_eq!(server.requests().len(), 1);
    }
}
#[tokio::test]
async fn response_follows_a_preset_switched_during_http_or_after_request() {
    use super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    use std::time::Duration;

    for (after_request, bound) in [(false, false), (true, false), (false, true)] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"preset":{"regex":[output_rule("seed", "original")]},
            "conversation":if bound { json!({"promptPresetId":"preset-a"}) } else { json!({}) }}));
        let original = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
        let mut other = original.clone();
        other["id"] = json!("preset-b");
        other["regex"] = json!([output_rule("seed", "other")]);
        harness.commit(WorkingSetCommit { replace_presets: Some(vec![original, other]), ..Default::default() });
        if after_request {
            let mut capture = output_host(false);
            capture.plugins = Some(PluginCapture { settled: true, replacer_after_request: 1, ..Default::default() });
            harness.intent.host = Some(capture);
        }
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        server.seen().await;
        let consumer = uuid::Uuid::new_v4();
        let call_id = if after_request {
            release.notify_one();
            let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            let HostExchange::Call { id, .. } = call else { panic!("successful reply did not enter afterRequest"); };
            Some(id)
        } else { None };
        harness.commit(WorkingSetCommit { root_mutations: Some(vec![RootMutation::Set { key: "botPresetsId".into(), value: json!("preset-b") }]), ..Default::default() });
        if let Some(id) = call_id {
            let answer = serde_json::from_value(json!({ "id":id, "index":0, "last":true,
                "text": r#"{"ok":false,"fallbackText":"42"}"# })).unwrap();
            assert!(matches!(port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap(), HostExchange::Idle));
        } else { release.notify_one(); }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if after_request { Phase::Failed } else { Phase::Completed }, "{:?}", execution.diagnostic);
        if after_request {
            assert_eq!(harness.evidence(&ticket).failure, failure("plugin", Some("result"), Some("replacer-after")));
        }
        assert_output_row(&harness, &ticket, &execution, if after_request { "42" } else if bound { "original" } else { "other" });
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn editoutput_keeps_equivalent_gui_selection_and_reads_same_preset_edits() {
    for (before, after) in [(None, json!(0)), (Some(json!(0)), json!("preset-a")),
        (Some(json!("preset-a")), json!(0)), (Some(json!("missing")), json!("preset-a"))] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"preset":{"regex":[output_rule("seed", "old")]}}));
        let mutation = before.map_or_else(|| RootMutation::Delete { key: "botPresetsId".into() },
            |value| RootMutation::Set { key: "botPresetsId".into(), value });
        harness.commit(WorkingSetCommit { root_mutations: Some(vec![mutation]), ..Default::default() });
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let mut preset = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
        preset["regex"] = json!([output_rule("seed", "new")]);
        harness.commit(WorkingSetCommit { root_mutations: Some(vec![RootMutation::Set { key: "botPresetsId".into(), value: after }]),
            replace_presets: Some(vec![preset]), ..Default::default() });
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, "new");
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn editoutput_retains_a_captured_override_independent_of_gui_selection() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
    let mut harness = output_harness(&server.origin, &json!({"preset":{"regex":[output_rule("seed", "gui")]}}));
    let original = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
    let mut captured = original.clone();
    captured["id"] = json!("preset-b");
    captured["regex"] = json!([output_rule("seed", "captured")]);
    harness.commit(WorkingSetCommit { replace_presets: Some(vec![original.clone(), captured.clone()]), ..Default::default() });
    harness.intent.effective_preset_id = "preset-b".into();
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    captured["regex"] = json!([output_rule("seed", "updated override")]);
    harness.commit(WorkingSetCommit { root_mutations: Some(vec![RootMutation::Set { key: "botPresetsId".into(), value: json!("preset-a") }]),
        replace_presets: Some(vec![original, captured]), ..Default::default() });
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "updated override");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn editoutput_follows_the_gui_selection_after_a_catalog_reorder_or_deletion() {
    for change in ["reorder", "delete", "delete-override"] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"preset":{"regex":[output_rule("seed", "original")]}}));
        let original = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
        let mut other = original.clone();
        other["id"] = json!("preset-b");
        other["regex"] = json!([output_rule("seed", "other")]);
        let mut catalog = vec![original.clone(), other.clone()];
        if change == "delete-override" {
            catalog.reverse();
            harness.intent.effective_preset_id = "preset-a".into();
        }
        harness.commit(WorkingSetCommit { replace_presets: Some(catalog), ..Default::default() });
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let catalog = if change == "reorder" { vec![other, original] } else { vec![other] };
        harness.commit(WorkingSetCommit { replace_presets: Some(catalog), ..Default::default() });
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{change}: {:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, "other");
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn editoutput_context_read_failure_is_terminal_without_an_output_offer() {
    let server = serve(vec![reply(r#""seed""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("seed", "result")]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    // Dispatch succeeds, then the new response-time read fails before any transformation or output admission.
    harness.faults(vec![None, None, Some(Fault::Unavailable)]);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("store", Some("response-context"), Some("output")));
    assert_eq!(harness.messages().len(), harness.message_count);
    assert_eq!(harness.evidence(&ticket).output, OutputState::None);
    assert!(execution.output.is_none());
    assert_eq!(server.requests().len(), 1);
}

fn ready_with_variables(harness: &mut Harness) -> ReadyOllama {
    harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
        key: UnitKey::new(&["character", "character", "globalLore"]).unwrap(),
        value: json!([{"id":"flag","key":"","alwaysActive":true,"content":"@@keep_activate_after_match\nOwned lore.","insertorder":100}]),
    }, lww::UnitMutation::Set {
        key: UnitKey::new(&["character", "character", "loreSettings"]).unwrap(),
        value: json!({"tokenBudget":1000,"scanDepth":10,"recursiveScanning":false}),
    }]), ..Default::default() });
    harness.intent.host = Some(output_host(false));
    harness.ready_unowned()
}

#[tokio::test]
async fn prepared_variables_precede_memory_http_and_feed_live_output_context() {
    for later_edit in [false, true] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("seed", "{{getvar::__internal_ka_flag}}()")]}}));
        let ready = ready_with_variables(&mut harness);
        let (ticket, revision) = (ready.ticket().clone(), harness.store.revision().unwrap());
        assert!(harness.conversation()["scriptstate"].get("$__internal_ka_flag").is_none());
        let task = harness.execute(ready);
        server.seen().await;
        assert_eq!(harness.conversation()["scriptstate"]["$__internal_ka_flag"], "true");
        assert_eq!(harness.conversation()["lastMemory"], "NewChat");
        let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
        assert!(request["messages"].as_array().unwrap().iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains("Owned lore."))));
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        assert_eq!(evidence.receipts.len(), 2);
        assert_eq!(evidence.receipts[1].revision, revision + 1);
        assert_eq!(evidence.affected_unit_keys[2], r#"["conversation","character","conversation","scriptstate"]"#);
        if later_edit {
            harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(),
                value: json!({"$__internal_ka_flag":"later","unrelated":{"keep":1}}),
            }]), ..Default::default() });
        }
        release.notify_one();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, if later_edit { "later()" } else { "true()" });
        assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), evidence);
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn prepared_session_metadata_survives_preflight_failure_and_cancel_keeps_admitted_effects() {
    for mode in ["before-variables", "before-memory", "preflight"] {
        let server = serve(vec![reply(r#""unused""#, None)]).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let ready = ready_with_variables(&mut harness);
        let (ticket, revision, memory) = (ready.ticket().clone(), harness.store.revision().unwrap(), harness.conversation().get("lastMemory").cloned());
        let execution = if mode == "preflight" {
            let production = OwnerLimits::production();
            let invalid = OwnerLimits { transport: super::ollama_transport::TransportLimits { max_request_bytes: 0, ..production.transport }, ..production };
            finish(harness.execute_with(ready, invalid)).await
        } else {
            let (entered, reached) = oneshot::channel();
            let (release, released) = mpsc::channel();
            let mut faults = vec![Some(Fault::Hold { entered, release: released })];
            if mode == "before-memory" { faults.insert(0, None); }
            harness.faults(faults);
            let task = harness.execute(ready);
            reached.await.unwrap();
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            release.send(()).unwrap();
            finish(task).await
        };
        assert_eq!(phase(&execution), if mode == "preflight" { Phase::Failed } else { Phase::Cancelled });
        assert_eq!(harness.conversation()["scriptstate"].get("$__internal_ka_flag").is_some(), mode != "before-variables");
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        let writes = i64::from(mode != "before-variables");
        assert_eq!(harness.store.revision().unwrap(), revision + writes);
        assert_eq!(evidence.receipts.len(), writes as usize + 1);
        if mode == "before-variables" { assert_eq!(harness.conversation().get("lastMemory"), memory.as_ref()); }
        else { assert_eq!(harness.conversation()["lastMemory"], "NewChat"); }
        assert_eq!((harness.evidence(&ticket).dispatch, server.requests().len(), harness.messages().len()), (DispatchState::None, 0, 3));
        // A later preparation answers with the settled record instead of evaluating its lore again.
        assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status) if status.phase != Phase::Running));
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn a_later_memory_edit_is_not_replayed_by_the_compatibility_segment() {
    for matching in [false, true] {
    let server = serve(vec![reply(r#""seed""#, None)]).await;
    let patch = if matching { json!({"conversation":{"lastMemory":"NewChat"}}) } else { json!({}) };
    let mut harness = setup(&server.origin, patch, None);
    let ready = harness.ready().await;
    let (entered, reached) = oneshot::channel();
    let (release, released) = mpsc::channel();
    harness.faults(vec![None, Some(Fault::Hold { entered, release: released })]);
    let task = harness.execute(ready);
    reached.await.unwrap();
    assert_eq!(harness.conversation()["lastMemory"], "NewChat");
    harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
        key: UnitKey::new(&["conversation", "character", "conversation", "lastMemory"]).unwrap(), value: json!("later marker"),
    }]), ..Default::default() });
    release.send(()).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(harness.conversation()["lastMemory"], "later marker");
    assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn lost_variable_reply_resolves_exact_receipt_without_memory_http_or_replay() {
    let server = serve(vec![reply(r#""unused""#, None)]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ready = ready_with_variables(&mut harness);
    let (ticket, revision) = (ready.ticket().clone(), harness.store.revision().unwrap());
    harness.faults(vec![Some(Fault::LoseReply)]);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("interrupted", Some("variables"), Some("preparation")));
    assert_eq!((harness.store.revision().unwrap(), harness.conversation()["scriptstate"]["$__internal_ka_flag"].clone()), (revision + 1, json!("true")));
    assert_eq!(harness.conversation()["lastMemory"], "NewChat");
    let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
    assert_eq!((evidence.receipts.len(), evidence.receipts[1].revision), (2, revision + 1));
    harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
        key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: json!({"$__internal_ka_flag":"foreign"}),
    }]), ..Default::default() });
    assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Failed);
    assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status) if status.phase == Phase::Failed));
    assert_eq!(harness.conversation()["scriptstate"]["$__internal_ka_flag"], "foreign");
    assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), evidence);
    assert_eq!((harness.evidence(&ticket).dispatch, server.requests().len(), harness.messages().len()), (DispatchState::None, 0, 3));
}

#[tokio::test]
async fn prepared_lore_variables_keep_later_foreign_keys_and_merge_unrelated_values() {
    for same_key in [false, true] {
        let server = serve(vec![reply(r#""seed""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[output_rule("seed", "{{getvar::__internal_ka_flag}}()")]}}));
        let ready = ready_with_variables(&mut harness);
        let ticket = ready.ticket().clone();
        let (entered, reached) = oneshot::channel();
        let (release, released) = mpsc::channel();
        harness.faults(vec![Some(Fault::Hold { entered, release: released })]);
        let task = harness.execute(ready);
        reached.await.unwrap();
        let mut foreign = json!({"unrelated":{"keep":1}});
        if same_key { foreign["$__internal_ka_flag"] = json!("later"); }
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: foreign.clone(),
        }]), ..Default::default() });
        release.send(()).unwrap();
        let execution = finish(task).await;
        assert!(matches!(harness.prepare(&ticket).await.unwrap(), ReadyPreparation::Existing(status)
            if status.phase == Phase::Completed));
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        if !same_key { foreign["$__internal_ka_flag"] = json!("true"); }
        assert_eq!(harness.conversation()["scriptstate"], foreign);
        assert_eq!(harness.conversation()["lastMemory"], "NewChat");
        assert_eq!(evidence.receipts.len(), 2);
        assert_output_row(&harness, &ticket, &execution, if same_key { "later()" } else { "true()" });
        assert_eq!(server.requests().len(), 1);
    }
}

fn commit_output_context_edit(harness: &mut Harness, variables: Value, defaults: Option<&Value>) {
    let mut mutations = vec![lww::UnitMutation::Set {
        key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value:variables,
    }];
    let presets = defaults.map(|defaults| {
        mutations.push(lww::UnitMutation::Set {
            key: UnitKey::new(&["character", "character", "defaultVariables"]).unwrap(), value:defaults["characterDefaultVariables"].clone(),
        });
        let mut preset = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
        preset["templateDefaultVariables"] = defaults["presetTemplateDefaultVariables"].clone();
        vec![preset]
    });
    harness.commit(WorkingSetCommit { unit_mutations:Some(mutations), replace_presets:presets, ..Default::default() });
}

#[tokio::test]
async fn selected_module_lore_variables_settle_in_order_before_memory_and_http() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""Module reply.""#, None))]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"enabledModules":["A","B"],"modules":[
            {"id":"B","lorebook":[{"id":"module-B","key":"","alwaysActive":true,"insertorder":100,
                "content":"@@keep_activate_after_match\nORDER-B"}]},
            {"id":"A","lorebook":[{"id":"module-A","key":"","alwaysActive":true,"insertorder":100,
                "content":"@@keep_activate_after_match\nORDER-A sees={{getvar::__internal_ka_module-B}}."}]}]},
        "preset":{"moduleIntergration":""},"character":{"globalLore":[],"loreSettings":{"tokenBudget":1000,"scanDepth":10,"recursiveScanning":false}},
        "conversation":{"localLore":[]}
    }));
    let ticket = harness.reserve();
    let revision = harness.store.revision().unwrap();
    assert!(harness.conversation()["scriptstate"].get("$__internal_ka_module-B").is_none());
    assert!(harness.conversation()["scriptstate"].get("$__internal_ka_module-A").is_none());
    let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    let task = harness.execute(ready);
    server.seen().await;
    assert_eq!(harness.conversation()["scriptstate"]["$__internal_ka_module-B"], "true");
    assert_eq!(harness.conversation()["scriptstate"]["$__internal_ka_module-A"], "true");
    assert_eq!(harness.conversation()["lastMemory"], "NewChat");
    let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
    let wire = request["messages"].as_array().unwrap().iter().map(|message| message["content"].as_str().unwrap()).collect::<Vec<_>>().join("\n");
    assert!(wire.contains("ORDER-A sees=true."), "{wire}");
    let effects = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
    // The interaction, then the prefix holding both module variables and the memory marker, all before the request.
    assert_eq!(effects.receipts.iter().map(|receipt| receipt.revision).collect::<Vec<_>>(), [revision + 1, revision + 2]);
    assert_eq!(harness.store.revision().unwrap(), revision + 2);
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "Module reply.");
    assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), effects);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn selected_module_output_reads_fresh_variables_and_defaults_without_replaying_lore() {
    let raw = raw_response_cases().into_iter().find(|raw| {
        let definition: ResponseCase = serde_json::from_str(raw.get()).unwrap();
        definition.id == "output-selected-module-fresh-defaults"
    }).unwrap();
    let case: Value = serde_json::from_str(raw.get()).unwrap();
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(&case["content"].to_string(), None))]).await;
    let mut harness = output_harness(&server.origin, &case);
    let ticket = harness.reserve();
    assert!(harness.conversation()["scriptstate"].get("$__internal_ka_module-fresh").is_none());
    let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    ready.pin_response_entropy(super::cbs::Entropy::pinned(now_millis() as f64, &[0.875]));
    let task = harness.execute(ready);
    server.seen().await;
    assert_eq!(harness.conversation()["scriptstate"]["$__internal_ka_module-fresh"], "true");
    assert_eq!(harness.conversation()["lastMemory"], "NewChat");
    let effects = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
    let mut variables = harness.conversation()["scriptstate"].clone();
    for (name, value) in case["midflightVariables"].as_object().unwrap() {
        variables[format!("{}{}", "$", name)] = value.clone();
    }
    variables["$__internal_ka_module-fresh"] = json!("foreign-lore");
    commit_output_context_edit(&mut harness, variables.clone(), case.get("midflightDefaults"));
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "new|new-character|new-template|foreign-new|foreign-lore|OUT-B");
    assert_eq!(harness.conversation()["scriptstate"], variables);
    assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), effects);
    assert_eq!(server.requests().len(), 1);
}


#[tokio::test]
async fn async_preparing_registration_precedes_normalization_and_same_id_promotion() {
    let server = serve(Vec::new()).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve();
    let (entered, release) = hold_preparation(&harness, 1);
    let task = harness.preparing(&ticket);
    entered.await.unwrap();
    let preparing = harness.store.generation_preparing(&ticket).unwrap().unwrap();
    let status = harness.evidence(&ticket);
    assert!(status.owned && !status.status.preparation_ready);
    assert_eq!((status.dispatch, status.output, status.cancel_decision), (DispatchState::None, OutputState::None, None));
    let journal: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
    assert!(journal["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["normalization"].get("Pending").is_some());
    let ReadyPreparation::Existing(duplicate) = prepared(harness.preparing(&ticket)).await.unwrap() else { panic!("duplicate must not prepare another prompt") };
    assert_eq!(duplicate.phase, Phase::Running);
    let (weak, control) = preparation_observer(&harness, &ticket);
    assert!(weak.upgrade().is_some());
    assert!(!control.is_cancelled());
    assert_eq!(harness.store.generation_preparing(&ticket).unwrap().unwrap().lifecycle_id, preparing.lifecycle_id);
    release.send(()).unwrap();
    let ReadyPreparation::Ready(ready) = prepared(task).await.unwrap() else { panic!("acknowledged preparation must promote") };
    assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().lifecycle_id, preparing.lifecycle_id);
    assert!(harness.store.generation_preparing(&ticket).unwrap().is_none());
    let budget = ready.preparation_budget().unwrap();
    assert!(budget.owned_bytes() > Budget::context_bytes());
    assert!(server.requests().is_empty());
    drop(ready);
    assert!(weak.upgrade().is_none());
    assert_eq!(budget.owned_bytes(), Budget::context_bytes());
    assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Cancelled);
}

fn owned_prefix_database(origin: &str, mode: &str) -> Value {
    use crate::persistent_store::generation::preparation_tests::database;
    let fixture = text_fixture();
    let mut case = fixture["cases"].as_array().unwrap().iter().find(|case| case["id"] == "trigger-modifychat").unwrap().clone();
    let effects = case["character"]["triggerscript"][0]["effect"].as_array_mut().unwrap();
    effects.push(json!({"type":"v2SetVar","operator":"=","var":"ownedPrefix","valueType":"value","value":"kept","indent":0}));
    effects.push(json!({"type":"v2SetAuthorNote","valueType":"value","value":"Owned note.","indent":0}));
    if mode == "context" { case["preset"]["maxContext"] = json!(1); case["preset"]["maxResponse"] = json!(0); }
    if mode == "tokenizer" {
        if case.get("messages").is_none() { case["messages"] = fixture["messages"].clone(); }
        case["messages"][2]["data"] = json!("<|endoftext|>");
    }
    if mode == "delete" { case["character"]["exampleMessage"] = json!("<user>: Synthetic example."); }
    if mode == "stopped" { effects_for_stop(&mut case); }
    let mut root = database(&case);
    root["ollamaURL"] = json!(origin);
    root["characters"][0]["chats"][0]["lastMemory"] = json!("old marker");
    root
}

fn effects_for_stop(case: &mut Value) {
    case["character"]["triggerscript"][0]["effect"].as_array_mut().unwrap().push(json!({"type":"v2StopPromptSending","indent":0}));
}

#[tokio::test]
async fn send_inlay_preview_close_interrupts_the_pending_hydration() {
    use super::{host_port::HostPort, preview::{self, Outcome, PreviewKind}};
    use std::{sync::atomic::{AtomicBool, Ordering}, time::{Duration, Instant}};
    let messages = json!([{"role":"user","chatId":"ask","data":"Look {{inlay::photo}}"}]);
    let mut harness = setup("http://127.0.0.1:9", json!({}), Some(messages));
    let snapshot = harness.store.generation_preview_snapshot(&harness.intent, false).unwrap();
    let port = Arc::new(HostPort::default());
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    harness.host.inlays = Some({
        let (started, cancelled) = (started.clone(), cancelled.clone());
        Arc::new(move |_, _, _, _, cancel| {
            started.notify_one();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel.load(Ordering::Acquire) && Instant::now() < deadline { std::thread::yield_now(); }
            cancelled.store(cancel.load(Ordering::Acquire), Ordering::Release);
            Err("cancelled".into())
        })
    });
    let emotions = Mutex::new(Vec::new());
    let preparing = preview::prepare(snapshot, PreviewKind::Prompt, &harness.host, Some(port.clone()), Default::default(),
        harness.access.memory_cache().unwrap(), owner::MAX_REQUEST_BYTES, &emotions,
        async |_| unreachable!("prompt preview never reads schema variables"));
    let lose_page = async { started.notified().await; port.close(); };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(preparing, lose_page) }).await.unwrap();
    assert!(matches!(outcome, Outcome::Preparation(_)));
    assert!(cancelled.load(Ordering::Acquire));
}

#[tokio::test]
async fn send_inlay_limit_keeps_the_start_trigger_prefix_and_fails_before_dispatch() {
    use tauri::Manager;
    let server = serve(Vec::new()).await;
    let mut database = owned_prefix_database(&server.origin, "set");
    database["characters"][0]["chats"][0]["message"][2]["data"] = json!("Listen {{inlay::sound}}");
    let mut harness = setup_database(database);
    let hash = crate::external_storage::lww_tests::small_asset(&mut harness.store, "assets/voice.wav", b"voice");
    harness.store.commit_asset_alias(&crate::persistent_store::AssetAlias {
        key: "sound".into(), object_hash: Some(hash), kind: "inlay".into(), size: 5,
        mime: "audio/wav".into(), name: "voice".into(), ext: "wav".into(),
        inlay_type: Some("audio".into()), width: None, height: None, metadata: json!({}),
    }, harness.store.revision().unwrap()).unwrap();
    let app = crate::test_app::mock_app();
    app.manage(crate::persistent_store::PersistentStoreState::with_test_store(harness.store.open_native_job_store().unwrap()));
    harness.host.inlays = Some(super::inlay_read::reader(app.handle().clone(), 4));
    let ticket = harness.reserve();
    let ReadyPreparation::Failed { error, status } = harness.prepare(&ticket).await.unwrap() else { panic!("expected limit") };
    assert_eq!(error, PreparationError::Invalid("limit:request-size-limit".into()));
    assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(error)));
    assert_eq!(harness.conversation()["scriptstate"]["$ownedPrefix"], "kept");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn async_preparing_real_prefix_is_durable_before_promotion_and_keeps_original_failures() {
    for mode in ["set", "delete", "context", "tokenizer", "stopped", "settings"] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, mode));
        let ticket = harness.reserve();
        if mode == "settings" {
            // A later root write can invalidate the provider capture without changing the prompt or its history fence.
            harness.commit(WorkingSetCommit {
                root_mutations: Some(vec![RootMutation::Set { key: "ollamaModel".into(), value: json!(false) }]),
                ..Default::default()
            });
        }
        let expected = match mode {
            "context" => Some(PreparationError::ContextLimit),
            "tokenizer" => Some(PreparationError::Tokenizer("disallowed_special_token".into())),
            "settings" => Some(PreparationError::Invalid("ollamaModel".into())),
            _ => None,
        };
        let (entered, release) = if expected.is_none() && mode != "stopped" { let pair = hold_preparation(&harness, 3); (Some(pair.0), Some(pair.1)) } else { (None, None) };
        let task = harness.preparing(&ticket);
        if let Some(entered) = entered {
            entered.await.unwrap();
            assert!(harness.store.generation_execution(&ticket).unwrap().is_none(), "{mode}");
            assert!(!harness.store.generation_status(&ticket).unwrap().preparation_ready);
            let prefix = harness.conversation();
            assert_eq!(prefix["scriptstate"]["$ownedPrefix"], "kept");
            assert_eq!(prefix["note"], "Owned note.");
            assert_eq!(prefix["message"][0]["data"], "Edited first question.");
            assert_eq!(prefix.get("lastMemory").cloned(), if mode == "delete" { None } else { Some(json!("NewChat")) });
            release.unwrap().send(()).unwrap();
        }
        let result = prepared(task).await.unwrap();
        match (result, expected) {
            (ReadyPreparation::Ready(ready), None) if mode != "stopped" => { assert!(ready.status().preparation_ready); drop(ready); }
            (ReadyPreparation::Existing(status), None) if mode == "stopped" => { assert!(status.stopped); assert_eq!(status.phase, Phase::Cancelled); }
            (ReadyPreparation::Failed { error, status }, Some(expected)) => { assert_eq!(error, expected, "{mode}"); assert_eq!(status.preparation_error, Some(expected)); assert_eq!(status.phase, Phase::Failed); }
            (other, expected) => panic!("unexpected {mode}: {other:?} {expected:?}"),
        }
        let after = harness.conversation();
        assert_eq!(after["scriptstate"]["$ownedPrefix"], "kept", "{mode}");
        assert_eq!(after["note"], "Owned note.", "{mode}");
        assert_eq!(after["message"][0]["data"], "Edited first question.", "{mode}");
        if matches!(mode, "context" | "tokenizer" | "stopped") { assert_eq!(after["lastMemory"], "old marker", "{mode}"); }
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        for _ in 0..2 { service::owner_status(&harness.store, &ticket).unwrap(); service::resolve_owner(&mut harness.store, &ticket).unwrap(); }
        assert_eq!(harness.conversation(), after);
        assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), evidence);
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn async_preparing_user_is_soft_and_every_later_hard_reason_keeps_the_first_durable_reason() {
    use super::preparation_owner::tests::gate_service_step;
    for cut in ["normalization", "running", "output", "prefix"] {
        for hard in [None, Some(CancelReason::Edit), Some(CancelReason::Plugin), Some(CancelReason::Authority), Some(CancelReason::Lifecycle)] {
            let server = serve(Vec::new()).await;
            let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
            let ticket = harness.reserve();
            let (entered, release) = hold_preparation(&harness, if cut == "prefix" { 2 } else { 1 });
            let task = harness.preparing(&ticket);
            entered.await.unwrap();
            let (weak, control) = preparation_observer(&harness, &ticket);
            let mut gate_registration = None;
            let step_release;
            if matches!(cut, "running" | "output") {
                let (registration, step_entered, unblock) = gate_service_step(&control, if cut == "output" { 1 } else { 0 }, cut == "output");
                gate_registration = Some(registration);
                release.send(()).unwrap();
                let _budget = step_entered.await.unwrap();
                step_release = Some(unblock);
            } else { step_release = Some(release); }
            let status = service::cancel_generation(&mut harness.store, &ticket).unwrap();
            assert_eq!(status.phase, Phase::Running, "{cut}");
            assert!(!control.is_cancelled(), "User must not poison preparation at {cut}");
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
            if let Some(reason) = hard {
                service::cancel_generation_for(&mut harness.store, &ticket, reason).unwrap();
                assert!(control.is_cancelled(), "later {reason:?} must be hard at {cut}");
                let preparing = harness.store.generation_preparing(&ticket).unwrap().unwrap();
                assert_eq!(preparing.cancel, Some(CancelReason::User)); assert!(preparing.hard_cancel);
            }
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            assert!(weak.upgrade().is_some());
            step_release.unwrap().send(()).unwrap();
            let result = prepared(task).await.unwrap();
            let ReadyPreparation::Existing(status) = result else { panic!("cancelled preparing must not produce a main dispatch") };
            assert_eq!(status.phase, Phase::Cancelled, "{cut} {hard:?}");
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
            assert_eq!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_some(), hard.is_none(), "{cut} {hard:?}");
            assert!(server.requests().is_empty());
            assert!(weak.upgrade().is_none());
            drop(gate_registration);
        }
    }

    // Ready uses the actual request cancellation control; an absent durable reply cannot erase its reason.
    for signal in [CancelReason::Authority, CancelReason::Edit, CancelReason::Plugin] {
        for durable in [None, Some(CancelReason::User), Some(CancelReason::Plugin)] {
            let server = serve(Vec::new()).await;
            let mut harness = setup(&server.origin, json!({}), None);
            let ticket = harness.reserve();
            let (entered, reached) = oneshot::channel();
            let (resume, paused) = mpsc::channel();
            harness.faults(vec![None, None, None, Some(Fault::Before(Box::new(move |_| {
                READY_HANDOFF.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                    entered.send(()).ok(); paused.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
                })));
            })))]);
            let task = harness.preparing(&ticket);
            reached.await.unwrap();
            assert!(harness.store.generation_preparing(&ticket).unwrap().is_none());
            assert!(harness.store.generation_execution(&ticket).unwrap().is_some());
            let (_, control) = preparation_observer(&harness, &ticket);
            let cancel = format!("$.journal.records.\"{}\".execution.cancel", ticket.sequence.0);
            harness.store.device_store().unwrap().connection().execute_batch(&format!(
                "CREATE TEMP TRIGGER deny_ready_cancel_reply BEFORE UPDATE ON device_settings
                 WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'{cancel}') IS NOT NULL
                 BEGIN SELECT RAISE(ABORT,'synthetic Ready cancellation write failure'); END;"
            )).unwrap();
            assert!(service::cancel_generation_for(&mut harness.store, &ticket, signal).is_err());
            assert!(control.is_cancelled());
            assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().cancel, None);
            harness.store.device_store().unwrap().connection().execute_batch("DROP TRIGGER deny_ready_cancel_reply").unwrap();
            if let Some(reason) = durable { service::cancel_generation_for(&mut harness.store, &ticket, reason).unwrap(); }
            resume.send(()).unwrap();
            let outcome = prepared(task).await.unwrap();
            let status = match durable {
                None => {
                    let ReadyPreparation::Ready(ready) = outcome else { panic!("signal-only Ready handoff retains the real capability until dispatch refusal") };
                    let execution = finish(harness.execute(ready)).await;
                    assert!(execution.dispatch_id.is_none());
                    execution.result.unwrap()
                }
                Some(_) => { let ReadyPreparation::Existing(status) = outcome else { panic!("durable cancellation settles before handoff") }; status }
            };
            assert_eq!(status.phase, Phase::Cancelled);
            let evidence = harness.evidence(&ticket);
            assert_eq!(evidence.cancel_decision, durable, "signal={signal:?}, durable={durable:?}");
            assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().terminal,
                Some(generation::TerminalDecision::Cancelled { reason: durable.unwrap_or(signal) }), "signal={signal:?}, durable={durable:?}");
            assert_eq!(evidence.dispatch, DispatchState::None);
            assert!(server.requests().is_empty());
        }
    }

}

#[tokio::test]
async fn async_preparing_lost_acknowledgements_never_restart_the_machine_or_dispatch() {
    for cut in [0, 2, 3] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
        let ticket = harness.reserve();
        let mut faults = (0..cut).map(|_| None).collect::<Vec<_>>(); faults.push(Some(Fault::LoseAcknowledgement)); harness.faults(faults);
        assert!(prepared(harness.preparing(&ticket)).await.is_err());
        let before = harness.conversation();
        let revision = harness.store.revision().unwrap();
        let receipts = stored_effect_receipts(&harness);
        let journal_receipts = journal_effect_receipts(&harness.store, &ticket);
        let mut pending = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap().receipts.into_iter()
            .map(|receipt| (receipt.request_id, receipt.digest, receipt.revision)).collect::<Vec<_>>();
        pending.sort();
        assert_eq!(pending, journal_receipts, "a live send names what it has stored so far: cut {cut}");
        assert_eq!(before["scriptstate"].get("$ownedPrefix").is_some(), cut != 0);
        let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
        assert_eq!(status.phase, if cut == 3 { Phase::Cancelled } else { Phase::Interrupted }, "cut {cut}");
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        let mut validated = evidence.receipts.iter().map(|receipt| (receipt.request_id.clone(), receipt.digest.clone(), receipt.revision)).collect::<Vec<_>>();
        validated.sort();
        assert_eq!(validated, journal_receipts);
        assert!(validated.iter().all(|receipt| receipts.contains(receipt)));
        assert_eq!(journal_effect_receipts(&harness.store, &ticket), journal_receipts);
        assert_eq!(stored_effect_receipts(&harness), receipts);
        assert_eq!(harness.store.revision().unwrap(), revision);
        let settled = journal(&harness.store);
        assert!(matches!(prepared(harness.preparing(&ticket)).await.unwrap(), ReadyPreparation::Existing(_)));
        assert_eq!(journal(&harness.store), settled);
        assert_eq!(harness.conversation(), before);
        assert_eq!(stored_effect_receipts(&harness), receipts);
        assert_eq!(harness.store.revision().unwrap(), revision);
        assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), evidence);
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn async_preparing_retention_survives_the_actual_response_consumer_and_early_failure() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, Reply::Respond { status: "200 OK", body: b"{invalid json".to_vec() })]).await;
    let mut harness = setup(&server.origin, json!({}), None);
    let ticket = harness.reserve();
    let (entered, resume) = hold_preparation(&harness, 1);
    let preparing = harness.preparing(&ticket);
    entered.await.unwrap();
    let (weak, control) = preparation_observer(&harness, &ticket);
    let (_registration, queued) = super::preparation_owner::tests::observe_service_queued(&control);
    resume.send(()).unwrap();
    let budget = queued.await.unwrap();
    let ReadyPreparation::Ready(ready) = prepared(preparing).await.unwrap() else { panic!("not ready") };
    let task = harness.execute(ready);
    server.seen().await;
    assert!(weak.upgrade().is_some()); assert!(budget.owned_bytes() > Budget::context_bytes());
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert!(weak.upgrade().is_none()); assert_eq!(budget.owned_bytes(), Budget::context_bytes());
    drop(control);
}


#[tokio::test]
async fn async_preparing_real_failed_carriers_preserve_their_original_diagnostic_without_fabricated_prefix() {
    use super::{preparation_owner::tests::{gate_service_admission, gate_service_step}, ollama_decode::CancelOrigin, prepare::PREPARATION_LIMITS};
    for cut in ["raw-finalize-admission", "raw-task-output", "prepared-error", "prepared-turn", "prepared-stop", "build-error", "join-loss"] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin,
            if cut == "prepared-stop" { "stopped" } else if matches!(cut, "prepared-turn" | "build-error") { "set" } else { "tokenizer" }));
        let ticket = harness.reserve();
        let (entered, release) = hold_preparation(&harness, 1);
        let task = harness.preparing(&ticket);
        entered.await.unwrap();
        let (weak, control) = preparation_observer(&harness, &ticket);
        let (_registration, step_entered, step_release) = if cut == "raw-finalize-admission" {
            gate_service_admission(&control, 1)
        } else { gate_service_step(&control, usize::from(cut.starts_with("prepared")), cut != "build-error") };
        release.send(()).unwrap();
        let budget = step_entered.await.unwrap();
        let held = if matches!(cut, "raw-finalize-admission" | "build-error") {
            Some(budget.reserve_owned(PREPARATION_LIMITS.max_owned_bytes - budget.owned_bytes()).unwrap())
        } else { None };
        if matches!(cut, "raw-task-output" | "prepared-error" | "prepared-turn" | "prepared-stop") { control.cancel_as(CancelOrigin::Owner); }
        if cut == "join-loss" { drop(step_release); } else { step_release.send(()).unwrap(); }
        let result = prepared(task).await.unwrap();
        if cut == "prepared-stop" {
            let ReadyPreparation::Existing(status) = result else { panic!("actual admitted stop remains S6 after internal cleanup") };
            assert_eq!((status.phase, status.stopped, status.preparation_error), (Phase::Cancelled, true, None));
            assert_eq!(harness.conversation()["scriptstate"]["$ownedPrefix"], "kept");
            assert!(weak.upgrade().is_none()); assert_eq!(budget.owned_bytes(), Budget::context_bytes());
            assert!(server.requests().is_empty());
            continue;
        }
        let ReadyPreparation::Failed { error, status } = result else { panic!("failed carrier cannot fabricate Ready at {cut}") };
        let converted = matches!(cut, "prepared-error" | "prepared-turn");
        assert_eq!(status.phase, if converted || cut == "build-error" { Phase::Failed } else { Phase::Interrupted }, "{cut}");
        let expected = match cut {
            "prepared-turn" => PreparationError::Invalid("cancelled".into()),
            "build-error" => PreparationError::Invalid("limit:owned-bytes".into()),
            "join-loss" => PreparationError::Invalid("preparation-worker-join".into()),
            _ => PreparationError::Tokenizer("disallowed_special_token".into()),
        };
        assert_eq!(error, expected, "{cut}");
        assert_eq!(status.preparation_error, if converted || cut == "build-error" { Some(expected) } else { None }, "{cut}");
        assert_eq!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_some(), converted, "{cut}");
        assert!(harness.store.generation_execution(&ticket).unwrap().is_none());
        assert_eq!(harness.evidence(&ticket).cancel_decision, None, "internal cleanup is not a requested hard cancellation");
        assert!(weak.upgrade().is_none());
        drop(held);
        assert_eq!(budget.owned_bytes(), Budget::context_bytes(), "{cut}");
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn async_preparing_abandoned_running_work_prevents_loss_recovery_until_actual_destruction() {
    use super::preparation_owner::tests::gate_service_step;
    for after in [false, true] { for hard_before_loss in [false, true] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
        let ticket = harness.reserve();
        let (entered, release) = hold_preparation(&harness, 1);
        let task = harness.preparing(&ticket);
        entered.await.unwrap();
        let (weak, control) = preparation_observer(&harness, &ticket);
        let (_registration, step_entered, step_release) = gate_service_step(&control, usize::from(after), after);
        release.send(()).unwrap();
        let budget = step_entered.await.unwrap();
        if hard_before_loss { service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Authority).unwrap(); }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(control.is_cancelled());
        assert!(weak.upgrade().is_some());
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
        assert!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_none());
        step_release.send(()).unwrap();
        // Weak liveness and the charged payload are the completion condition, not task scheduling time.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while weak.upgrade().is_some() { tokio::task::yield_now().await; }
        }).await.unwrap();
        assert_eq!(budget.owned_bytes(), Budget::context_bytes());
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Interrupted);
        assert!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_none());
        assert!(server.requests().is_empty());
    } }
}

#[test]
fn async_preparing_queued_machine_is_not_recovered_while_its_real_job_still_owns_the_operation() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
    runtime.block_on(async {
        let server = serve(Vec::new()).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let ticket = harness.reserve();
        let (entered, queued) = oneshot::channel();
        let (configured, observer) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let queued_ticket = ticket.clone();
        harness.faults(vec![None, Some(Fault::After(Box::new(move |store| {
            let (_, control) = owner::preparation_control(&owner::scope(store).unwrap(), &queued_ticket).unwrap();
            configured.send(super::preparation_owner::tests::observe_service_queued(&control)).ok();
            tokio::task::spawn_blocking(move || { entered.send(()).unwrap(); wait.recv_timeout(std::time::Duration::from_secs(30)).unwrap(); });
        })))]);
        let task = harness.preparing(&ticket);
        let (_registration, actual_queued) = observer.await.unwrap();
        queued.await.unwrap();
        let budget = actual_queued.await.unwrap();
        let (weak, control) = preparation_observer(&harness, &ticket);
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        assert!(!control.is_cancelled());
        service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Authority).unwrap();
        assert!(control.is_cancelled());
        assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
        assert!(weak.upgrade().is_some());
        release.send(()).unwrap();
        let ReadyPreparation::Existing(status) = prepared(task).await.unwrap() else { panic!("queued hard stop must not run a main request") };
        assert_eq!(status.phase, Phase::Cancelled);
        assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
        assert!(weak.upgrade().is_none());
        assert_eq!(budget.owned_bytes(), Budget::context_bytes());
        assert!(server.requests().is_empty());
    });
}


#[tokio::test]
async fn async_preparing_flushes_pending_hard_after_admission_reopens_and_replaces_provisional_user_evidence() {
    for committed_user in [false, true] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
        let ticket = harness.reserve();
        let (entered, resume) = hold_preparation(&harness, 2);
        let task = harness.preparing(&ticket);
        entered.await.unwrap();
        let (_, control) = preparation_observer(&harness, &ticket);
        if committed_user { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        let cancel = format!("$.journal.records.\"{}\".preparing.cancel", ticket.sequence.0);
        harness.store.device_store().unwrap().connection().execute_batch(&format!(
            "CREATE TEMP TRIGGER deny_preparing_cancel BEFORE UPDATE ON device_settings
             WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'{cancel}') IS NOT NULL
             BEGIN SELECT RAISE(ABORT,'synthetic preparing cancellation write failure'); END;"
        )).unwrap();
        let unchanged = journal(&harness.store);
        if !committed_user { assert!(service::cancel_generation(&mut harness.store, &ticket).is_err()); }
        assert_eq!(journal(&harness.store), unchanged);
        assert!(!control.is_cancelled());
        assert!(service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Authority).is_err());
        assert_eq!(journal(&harness.store), unchanged);
        assert!(control.is_cancelled());
        // The failed calls have not silently become journal decisions.
        assert_eq!(harness.store.generation_preparing(&ticket).unwrap().unwrap().cancel,
            if committed_user { Some(CancelReason::User) } else { None });
        harness.store.device_store().unwrap().connection().execute_batch("DROP TRIGGER deny_preparing_cancel").unwrap();
        resume.send(()).unwrap();
        let ReadyPreparation::Existing(status) = prepared(task).await.unwrap() else { panic!("pending hard must stop the retained completion") };
        assert_eq!(status.phase, Phase::Cancelled);
        assert_eq!(harness.evidence(&ticket).cancel_decision,
            Some(if committed_user { CancelReason::User } else { CancelReason::Authority }));
        assert!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_none());
        assert!(harness.store.generation_execution(&ticket).unwrap().is_none());
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn async_preparing_resolves_a_real_variables_receipt_and_retains_unknown_receipt_ownership() {
    for uncertain in [false, true] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
        let ticket = harness.reserve();
        harness.faults(vec![None, None, Some(if uncertain { Fault::InterruptedOffer } else { Fault::LoseReply })]);
        assert!(prepared(harness.preparing(&ticket)).await.is_err());
        let before = harness.conversation();
        let revision = harness.store.revision().unwrap();
        assert!(harness.store.generation_status(&ticket).unwrap().pending_commit);
        assert!(owner::registered(&owner::scope(&harness.store).unwrap(), &ticket));
        if uncertain {
            let original_journal = journal(&harness.store);
            let original_receipts = stored_effect_receipts(&harness);
            let original_intents = pending_effect_intents(&harness.store);
            let original_owner = harness.evidence(&ticket);
            let body: Value = serde_json::from_str(&original_journal).unwrap();
            let request = body["journal"]["records"][ticket.sequence.0.to_string()]["attempt"]["request_id"].as_str().unwrap();
            assert!(original_intents.iter().any(|row| row.0 == request));
            let quarantine = |store: &PersistentStore| store.device_store().unwrap().connection().query_row(
                "SELECT failures,error,quarantined FROM lww_intent_failures WHERE request_id=?1", [request],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))).unwrap();
            let original_quarantine = quarantine(&harness.store);
            assert_eq!(original_quarantine, (3, "synthetic".into(), 1));
            // The page takes over what the send had stored before the commit that was given up.
            let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
            assert!(!evidence.receipts.is_empty());
            assert!(evidence.receipts.iter().all(|receipt| receipt.request_id != request && receipt.revision <= revision));
            assert!(matches!(service::resolve_owner(&mut harness.store, &ticket), Err(StoreError::CommitBusy)));
            assert!(harness.store.generation_status(&ticket).unwrap().pending_commit);
            assert_eq!(journal(&harness.store), original_journal);
            assert_eq!(stored_effect_receipts(&harness), original_receipts);
            assert_eq!(pending_effect_intents(&harness.store), original_intents);
            assert_eq!(quarantine(&harness.store), original_quarantine);
            assert_eq!(harness.store.revision().unwrap(), revision);
            assert_eq!(harness.conversation(), before);
            assert_eq!(harness.store.generation_effects_evidence(&ticket).unwrap().unwrap(), evidence);
            assert_eq!(harness.evidence(&ticket), original_owner);
            assert!(owner::registered(&owner::scope(&harness.store).unwrap(), &ticket));
            assert!(original_owner.owned);
            assert_eq!(original_owner.output, OutputState::Unavailable);
            assert!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_none());
            switch_binding(&mut harness.store);
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Stale);
        } else {
            let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
            assert_eq!((status.phase, status.pending_commit), (Phase::Interrupted, false));
            assert_eq!(harness.conversation()["scriptstate"]["$ownedPrefix"], "kept");
            let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
            assert!(evidence.receipts.iter().any(|receipt| receipt.revision == revision));
            assert_eq!(harness.conversation(), before);
            assert_eq!(harness.store.revision().unwrap(), revision);
            assert!(!owner::registered(&owner::scope(&harness.store).unwrap(), &ticket));
        }
        assert!(server.requests().is_empty());
    }
}


#[tokio::test]
async fn async_preparing_explicit_joined_hard_settlement_obligation_survives_its_store_failure() {
    let server = serve(Vec::new()).await;
    let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
    let ticket = harness.reserve();
    let (entered, resume) = hold_preparation(&harness, 2);
    let task = harness.preparing(&ticket);
    entered.await.unwrap();
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::Authority).unwrap();
    let phase = format!("$.journal.records.\"{}\".phase", ticket.sequence.0);
    harness.access.store.lock().unwrap().device_store().unwrap().connection().execute_batch(&format!(
        "CREATE TEMP TRIGGER deny_joined_hard_ack BEFORE UPDATE ON device_settings
         WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'{phase}')='cancelled'
         BEGIN SELECT RAISE(ABORT,'synthetic joined hard settlement failure'); END;"
    )).unwrap();
    resume.send(()).unwrap();
    assert!(prepared(task).await.is_err());
    assert!(owner::registered(&owner::scope(&harness.store).unwrap(), &ticket));
    assert_eq!(harness.store.generation_status(&ticket).unwrap().phase, Phase::Running);
    harness.access.store.lock().unwrap().device_store().unwrap().connection().execute_batch("DROP TRIGGER deny_joined_hard_ack").unwrap();
    let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
    assert_eq!(status.phase, Phase::Cancelled, "the explicit joined decision is distinct from true loss");
    assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
    assert!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_none());
    assert!(!owner::registered(&owner::scope(&harness.store).unwrap(), &ticket));
    assert!(server.requests().is_empty());
}


#[tokio::test]
async fn async_preparing_hard_denial_linearizes_at_real_effect_and_promotion_admission() {
    for cut in ["before", "after", "promotion", "drop"] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
        let ticket = harness.reserve();
        let (entered, reached) = oneshot::channel::<Option<String>>();
        let (resume, paused) = mpsc::channel();
        let observed_request = Arc::new(Mutex::new(None::<String>));
        let observer = observed_request.clone();
        let setup = Fault::Before(Box::new(move |_| {
            if cut == "promotion" {
                generation::BEFORE_PREPARING_JOURNAL_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                    entered.send(None).ok(); paused.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
                })));
            } else if cut == "after" {
                lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |commit| {
                    *observer.lock().unwrap() = commit.request_id.clone();
                })));
                lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                    entered.send(observed_request.lock().unwrap().clone()).ok(); paused.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
                })));
            } else {
                lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |commit| {
                    entered.send(commit.request_id.clone()).ok(); paused.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
                })));
            }
        }));
        let mut faults = vec![None, None]; if cut == "promotion" { faults.push(None); } faults.push(Some(setup)); harness.faults(faults);
        let mut task = Some(harness.preparing(&ticket));
        let request = reached.await.unwrap();
        let (weak, control) = preparation_observer(&harness, &ticket);
        let revision = harness.store.revision().unwrap();
        let evidence = harness.store.generation_effects_evidence(&ticket).unwrap();
        assert_eq!(evidence.is_some(), cut != "after", "an open commit has no evidence yet: {cut}");
        let receipts = stored_effect_receipts(&harness);
        let journal_receipts = journal_effect_receipts(&harness.store, &ticket);
        let held = matches!(cut, "before" | "drop").then(|| hold_admission(&harness.store));
        if cut == "drop" {
            let task = task.take().unwrap(); task.abort(); assert!(task.await.unwrap_err().is_cancelled());
        } else {
            assert_eq!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::Authority), owner::Presence::Live);
        }
        assert!(control.is_cancelled());
        if let Some((release, holder)) = held { release.send(()).unwrap(); holder.join().unwrap(); }
        resume.send(()).unwrap();
        if cut == "drop" {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while weak.upgrade().is_some() { tokio::task::yield_now().await; }
            }).await.unwrap();
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Interrupted);
        } else {
            let ReadyPreparation::Existing(status) = prepared(task.take().unwrap()).await.unwrap() else { panic!("hard invalidation must never fabricate Ready") };
            assert_eq!(status.phase, Phase::Cancelled, "{cut}");
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::Authority));
        }
        assert!(harness.store.generation_execution(&ticket).unwrap().is_none(), "hard before promotion cannot create Execution: {cut}");
        let after = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        let prefix = harness.conversation();
        let admitted = matches!(cut, "after" | "promotion");
        assert_eq!(prefix["scriptstate"].get("$ownedPrefix").is_some(), admitted, "{cut}");
        let after_receipts = stored_effect_receipts(&harness);
        let after_journal_receipts = journal_effect_receipts(&harness.store, &ticket);
        let mut validated = after.receipts.iter().map(|receipt| (receipt.request_id.clone(), receipt.digest.clone(), receipt.revision)).collect::<Vec<_>>();
        validated.sort();
        assert_eq!(validated, after_journal_receipts);
        assert!(validated.iter().all(|receipt| after_receipts.contains(receipt)));
        if let Some(request) = request {
            assert_eq!(after.receipts.iter().filter(|receipt| receipt.request_id == request).count(), usize::from(cut == "after"));
            let intents: i64 = harness.store.device_store().unwrap().connection().query_row(
                "SELECT count(*) FROM lww_intents WHERE request_id=?1", [&request], |row| row.get(0)).unwrap();
            assert_eq!(intents, 0, "{cut}");
            let added = after_receipts.iter().filter(|receipt| !receipts.contains(receipt)).collect::<Vec<_>>();
            assert_eq!(added.len(), usize::from(cut == "after"));
            if cut == "after" { assert_eq!(added[0].0, request); }
        }
        if cut == "promotion" { assert_eq!(Some(after), evidence); assert_eq!(harness.store.revision().unwrap(), revision); }
        if cut != "after" {
            assert_eq!(after_receipts, receipts, "no new library request was admitted: {cut}");
            assert_eq!(after_journal_receipts, journal_receipts, "no new journal receipt was admitted: {cut}");
        }
        if !admitted { assert_eq!(harness.store.revision().unwrap(), revision); }
        let reopened = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value, prefix);
        assert_eq!(reopened.revision().unwrap(), harness.store.revision().unwrap());
        assert!(server.requests().is_empty());
    }
}


#[tokio::test]
async fn async_preparing_joined_hard_obligation_survives_the_first_failed_pending_flush() {
    for user_first in [false, true] { for original_failure in [false, true] {
        let server = serve(Vec::new()).await;
        let mut harness = setup_database(owned_prefix_database(&server.origin, if original_failure { "tokenizer" } else { "set" }));
        let ticket = harness.reserve();
        let (entered, resume) = hold_preparation(&harness, 2);
        let task = harness.preparing(&ticket);
        entered.await.unwrap();
        if user_first { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        assert_eq!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::Authority), owner::Presence::Live);
        let hard = format!("$.journal.records.\"{}\".preparing.hard_cancel", ticket.sequence.0);
        harness.access.store.lock().unwrap().device_store().unwrap().connection().execute_batch(&format!(
            "CREATE TEMP TRIGGER deny_first_hard_flush BEFORE UPDATE ON device_settings
             WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'{hard}')=1
             BEGIN SELECT RAISE(ABORT,'synthetic first pending hard flush failure'); END;"
        )).unwrap();
        resume.send(()).unwrap();
        let failure = prepared(task).await.unwrap_err();
        assert_eq!(failure.diagnostic, original_failure.then(|| PreparationError::Tokenizer("disallowed_special_token".into())));
        assert_eq!(harness.store.generation_status(&ticket).unwrap().phase, Phase::Running);
        assert!(!harness.store.generation_preparing(&ticket).unwrap().unwrap().hard_cancel);
        harness.access.store.lock().unwrap().device_store().unwrap().connection().execute_batch("DROP TRIGGER deny_first_hard_flush").unwrap();
        let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
        assert_eq!(status.phase, Phase::Cancelled, "joined hard decision must survive its first fallible flush");
        assert_eq!(harness.evidence(&ticket).cancel_decision, Some(if user_first { CancelReason::User } else { CancelReason::Authority }));
        assert!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_none());
        assert!(server.requests().is_empty());
    } }
}

#[tokio::test]
async fn async_preparing_diagnostics_survive_store_access_acknowledgement_and_task_failure() {
    use super::{preparation_owner::tests::gate_service_admission, prepare::PREPARATION_LIMITS};
    for raw in [false, true] {
        for cut in ["before", "after", "panic"] {
            let server = serve(Vec::new()).await;
            let mut harness = setup_database(owned_prefix_database(&server.origin, "tokenizer"));
            let ticket = harness.reserve();
            let fault = match cut {
                "before" => Fault::Unavailable,
                "after" => Fault::LoseAcknowledgement,
                _ => Fault::Before(Box::new(|_| panic!("synthetic store task panic before failure settlement"))),
            };
            let mut held = None;
            let mut registration = None;
            let task = if raw {
                let (entered, resume) = hold_preparation(&harness, 1);
                let task = harness.preparing(&ticket);
                entered.await.unwrap();
                let (_, control) = preparation_observer(&harness, &ticket);
                let (gate, reached, release) = gate_service_admission(&control, 1);
                registration = Some(gate);
                harness.faults(vec![Some(fault)]);
                resume.send(()).unwrap();
                let budget = reached.await.unwrap();
                held = Some(budget.reserve_owned(PREPARATION_LIMITS.max_owned_bytes - budget.owned_bytes()).unwrap());
                release.send(()).unwrap();
                task
            } else { harness.faults(vec![None, None, Some(fault)]); harness.preparing(&ticket) };
            let failure = prepared(task).await.unwrap_err();
            assert_eq!(failure.diagnostic, Some(PreparationError::Tokenizer("disallowed_special_token".into())), "raw={raw} {cut}");
            assert!(matches!(failure.source, StoreError::Validation { .. }), "store/task error remains independent");
            let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
            let committed_failure = !raw && cut == "after";
            assert_eq!(status.phase, if committed_failure { Phase::Failed } else { Phase::Interrupted });
            assert_eq!(harness.conversation()["scriptstate"].get("$ownedPrefix").is_some(), committed_failure);
            assert!(server.requests().is_empty());
            drop(held); drop(registration);
        }
    }
}

// A setting changed after the reservation that the route does not serve fails the run when it starts, which keeps
// the interaction count it committed first and writes no variable.
#[tokio::test]
async fn async_preparing_a_setting_changed_after_the_reservation_fails_the_run_with_its_name() {
    let server = serve(Vec::new()).await;
    let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
    let ticket = harness.reserve();
    let before = harness.conversation();
    harness.faults(vec![Some(Fault::After(Box::new(move |store| {
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), root_mutations: Some(vec![
            RootMutation::Set { key: "banCharacterset".into(), value: json!(["NotAScript"]) },
        ]), ..Default::default() }).unwrap();
    })))]);
    let original = PreparationError::Invalid("banCharacterset".into());
    let ReadyPreparation::Failed { error, status } = prepared(harness.preparing(&ticket)).await.unwrap() else { panic!("the run must report the setting") };
    assert_eq!((error, status.phase, status.preparation_error), (original.clone(), Phase::Failed, Some(original)));
    let evidence = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
    assert_eq!(evidence.affected_unit_keys, [r#"["root","statics"]"#, r#"["character","character","lastInteraction"]"#]);
    assert_eq!(harness.conversation(), before);
    assert!(harness.store.generation_execution(&ticket).unwrap().is_none());
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn async_preparing_retention_follows_variables_and_memory_blocking_data_on_caller_drop() {
    for segment in [0, 1] {
        for after in [false, true] { for fail in [false, true] {
            let server = serve(Vec::new()).await;
            let mut harness = setup_database(owned_prefix_database(&server.origin, "set"));
            let ticket = harness.reserve();
            let (entered, resume) = hold_preparation(&harness, 1);
            let preparing = harness.preparing(&ticket);
            entered.await.unwrap();
            let (_, preparing_control) = preparation_observer(&harness, &ticket);
            let (_registration, queued) = super::preparation_owner::tests::observe_service_queued(&preparing_control);
            resume.send(()).unwrap();
            let budget = queued.await.unwrap();
            let ReadyPreparation::Ready(ready) = prepared(preparing).await.unwrap() else { panic!("not ready") };
            let (weak, control) = preparation_observer(&harness, &ticket);
            let (entered, reached) = oneshot::channel();
            let (release, wait) = mpsc::channel();
            let mut faults = (0..segment).map(|_| None).collect::<Vec<_>>();
            faults.push(Some(Fault::Retained { after, fail, entered, release: wait })); harness.faults(faults);
            let task = harness.execute(ready);
            reached.await.unwrap();
            task.abort(); assert!(task.await.unwrap_err().is_cancelled());
            assert!(control.is_cancelled());
            assert!(weak.upgrade().is_some(), "actual segment data must retain the same operation");
            assert!(budget.owned_bytes() > Budget::context_bytes(), "actual segment data must retain its admitted charge");
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            release.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while weak.upgrade().is_some() { tokio::task::yield_now().await; }
            }).await.unwrap();
            assert_eq!(budget.owned_bytes(), Budget::context_bytes());
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase,
                if segment == 1 && after { Phase::Interrupted } else { Phase::Cancelled });
            assert!(server.requests().is_empty());
        } }
    }
}

// The owned preparation's library commits wait within their bound for device admission a renderer command holds: a
// bounded wait ends the turn interrupted with nothing committed, and a hold released in time lets it prepare.
#[tokio::test]
async fn async_preparing_commits_wait_within_their_bound_for_device_admission_a_renderer_command_holds() {
    for bounded in [false, true] {
        let server = serve(Vec::new()).await;
        let mut harness = setup(&server.origin, json!({}), None);
        let since = now_millis();
        let ticket = harness.reserve();
        let revision = harness.store.revision().unwrap();
        let deadline = std::time::Duration::from_millis(if bounded { 150 } else { 10_000 });
        harness.access.store.lock().unwrap().set_admission_wait(admission_wait(deadline));
        // Only the wait within the segments is left.
        harness.host.receive_wait = Some(std::time::Duration::ZERO);
        let (entered, reached) = oneshot::channel();
        // The capture segment's interaction commit is the first one that needs device admission.
        harness.faults(vec![None, Some(Fault::Before(Box::new(move |_| {
            lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_commit| { entered.send(()).ok(); })));
        })))]);
        let (release, holder) = hold_admission(&harness.store);
        let started = std::time::Instant::now();
        let task = harness.preparing(&ticket);
        tokio::time::timeout(std::time::Duration::from_secs(60), reached).await.expect("the commit did not reach admission").unwrap();
        if bounded {
            // Ends while the renderer still holds admission, after waiting out its bound.
            let result = prepared(task).await;
            let waited = started.elapsed();
            let observed = harness.store.revision().unwrap();
            release.send(()).unwrap();
            holder.join().unwrap();
            assert!(matches!(result.map_err(|error| error.source), Err(StoreError::CommitBusy)));
            assert!(waited >= deadline, "{waited:?}");
            assert_eq!(observed, revision);
            let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
            assert_eq!((status.phase, status.pending_commit, status.preparation_ready), (Phase::Interrupted, false, false));
            assert!(harness.store.read_root(None).unwrap().value["statics"].is_null());
            assert_eq!(harness.store.revision().unwrap(), revision);
        } else {
            release.send(()).unwrap();
            holder.join().unwrap();
            let ReadyPreparation::Ready(ready) = prepared(task).await.unwrap() else { panic!("a wait released within its bound prepares") };
            assert!(ready.status().preparation_ready);
            assert_send_effects(&harness, since);
        }
        assert_eq!(server.requests().len(), 0);
    }
}
