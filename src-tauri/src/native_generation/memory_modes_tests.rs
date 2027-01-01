//! Memory modes, local embeddings and local summaries.
use super::memory_send::{database, hanurai_database, memory, preparing_plugins, reserve_plugins, response, stored_conversation, verify_requests,
    staged_summaries, verify_run_failure, CAPTURE, CASES};
use super::*;
use crate::native_generation::{host_port::{HostExchange, HostPort}, owner::HypaProgress};
use std::time::Duration;

const LOCAL_CHAT_MODEL: &str = "Qwen3-1.7B-q4f32_1-MLC";

/// The recorded case, its steps' answers and what TypeScript sent and stored.
fn recorded(id: &str) -> (Value, Value, Value) {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let index = cases["cases"].as_array().unwrap().iter().position(|entry| entry["id"] == id).unwrap();
    assert_eq!(expected["cases"][index]["id"], id);
    (cases["base"].clone(), cases["cases"][index].clone(), expected["cases"][index]["result"].clone())
}

/// What the page does with one summary request.
#[derive(Debug, Clone, Copy)]
enum Chat { Reply(&'static str), Fail(&'static str), Stop, Lost }

struct LocalChats {
    harness: Harness,
    ticket: Ticket,
    before: Value,
    prepared: ReadyPreparation,
    progress: Vec<Option<HypaProgress>>,
}

/// Prepares a recorded HypaV3 send whose summaries come from a chat model of the page.
async fn local_chats(entry: &Value, base: &Value, trace: &Value, server: &loopback::Server, chats: &[Chat]) -> LocalChats {
    let id = entry["id"].as_str().unwrap();
    let mut root = database(base, entry, &server.origin);
    let settings = &mut root["hypaV3Presets"][0]["settings"];
    settings["summarizationModel"] = json!(LOCAL_CHAT_MODEL);
    // The limits of the auxiliary model do not apply.
    settings["summarizationMaxConcurrent"] = json!(3);
    settings["summarizationRequestsPerMinute"] = json!(1);
    let mut harness = setup_database(root);
    let mut host = output_host(false);
    host.local_distil_bart = true;
    harness.intent.host = Some(host);
    let (sender, mut updates) = mpsc_unbounded();
    harness.host = harness.host.with_hypa_progress(Arc::new(move |event| { let _ = sender.send(event); }));
    let before = harness.conversation();
    harness.intent.target.expected_revision = harness.store.revision().unwrap();
    let (ticket, _, inference, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, None).unwrap();
    assert!(inference.local_summary && inference.local_embedding.is_none(), "{id}");
    let port = Arc::<HostPort>::default();
    let consumer = uuid::Uuid::new_v4();
    let task = tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), harness.host.clone(), harness.access.clone(),
        Arc::default(), Some(port.clone()), None));
    for (index, chat) in chats.iter().enumerate() {
        let offered = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id: call, .. } = offered else { panic!("{id}: missing summary {index}: {offered:?}") };
        let recorded: Value = serde_json::from_str(trace[index]["body"].as_str().unwrap()).unwrap();
        let [user, system] = recorded["messages"].as_array().unwrap().as_slice() else { panic!("{id}: summary messages") };
        assert_eq!(serde_json::to_value(&offered).unwrap()["call"],
            json!({"kind":"localSummary","model":LOCAL_CHAT_MODEL,"messages":[system, user]}), "{id}: summary {index}");
        assert_eq!(harness.conversation(), before, "{id}: pending summary {index}");
        let answer = match chat {
            Chat::Reply(text) => json!({"ok":true,"value":text}),
            Chat::Fail(message) => json!({"ok":false,"message":message}),
            Chat::Stop => {
                service::cancel_generation(&mut harness.store, &ticket).unwrap();
                let released = port.exchange(consumer, true, Some(call), None, Duration::from_secs(20)).await.unwrap();
                assert!(matches!(released, HostExchange::Cancelled { id } if id == call), "{id}: Stop releases the model");
                break;
            }
            Chat::Lost => { port.close(); break; }
        };
        let part = serde_json::from_value(json!({"id":call,"index":0,"last":true,"text":answer.to_string()})).unwrap();
        port.exchange(consumer, true, Some(call), Some(part), Duration::ZERO).await.unwrap();
    }
    let prepared = prepared(task).await.unwrap();
    let mut progress = Vec::new();
    while let Ok(update) = updates.try_recv() { progress.push(update); }
    LocalChats { harness, ticket, before, prepared, progress }
}

fn mpsc_unbounded<T>() -> (tokio::sync::mpsc::UnboundedSender<T>, tokio::sync::mpsc::UnboundedReceiver<T>) {
    tokio::sync::mpsc::unbounded_channel()
}

impl LocalChats {
    fn assert_failed(&self, message: &str) {
        let ReadyPreparation::Failed { error: PreparationError::Memory(shown), status } = &self.prepared
            else { panic!("the summary failure was not shown: {:?}", self.prepared) };
        assert_eq!(shown, message);
        assert_eq!(status.phase, Phase::Failed);
        assert_eq!(self.harness.evidence(&self.ticket).dispatch, DispatchState::None);
    }

    /// The stored conversation holds exactly the summaries made before the run ended.
    fn assert_stored(&self, summaries: Option<&Value>) {
        let mut expected = self.before.clone();
        if let Some(summaries) = summaries { expected["hypaV3Data"] = json!({ "summaries": summaries }); }
        let reopened = PersistentStore::open(self.harness.directory.path()).unwrap();
        assert_eq!(stored_conversation(&reopened, "conversation"), expected);
    }
}

#[tokio::test]
async fn hypa_v3_summaries_of_a_page_model_store_and_send_what_typescript_does() {
    use HypaProgress::Summary;
    for (id, progress) in [("hypav3-summary-success", vec![]), ("hypav3-experimental-summary-success", vec![Some(Summary(0)), None])] {
        let (base, entry, result) = recorded(id);
        let server = serve(vec![response(&entry["steps"][1])]).await;
        let run = local_chats(&entry, &base, &result["trace"], &server, &[Chat::Reply("<think>Two turns.</think> Synthetic summary A.\n")]).await;
        assert_eq!(run.progress, progress, "{id}");
        let ReadyPreparation::Ready(ready) = run.prepared else { panic!("{id}: {:?}", run.prepared) };
        let execution = finish(run.harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}");
        verify_requests(&server.requests(), &result["trace"].as_array().unwrap()[1..], &entry["steps"].as_array().unwrap()[1..], id);
        assert_eq!(memory(&run.harness.conversation()), result["afterReloadStored"], "{id}");
    }
}

#[tokio::test]
async fn hypa_v3_keeps_the_page_summaries_made_before_a_failure_stop_or_lost_page() {
    for id in ["hypav3-partial-summary-retained", "hypav3-experimental-partial-summary"] {
        let (base, entry, result) = recorded(id);
        let kept = &result["afterReloadStored"]["hypaV3Data"]["value"]["summaries"];
        for (last, error) in [
            (Chat::Fail("Error: Synthetic device loss."), Some("[HypaV3] Summarization failed: Error: Synthetic device loss.")),
            (Chat::Lost, Some("[HypaV3] Summarization failed: Error: Local summary host is unavailable.")),
            (Chat::Stop, None),
        ] {
            let server = serve(Vec::new()).await;
            let run = local_chats(&entry, &base, &result["trace"], &server, &[Chat::Reply("Synthetic summary A."), last]).await;
            match error {
                Some(message) => run.assert_failed(message),
                None => {
                    assert!(matches!(&run.prepared, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled), "{id}: {:?}", run.prepared);
                    assert_eq!(run.harness.evidence(&run.ticket).cancel_decision, Some(CancelReason::User));
                }
            }
            run.assert_stored(Some(kept));
            if id.contains("experimental") { assert_eq!(run.progress.last(), Some(&None), "{id} {last:?}: the queue display closes"); }
            assert!(server.requests().is_empty(), "{id} {last:?}");
        }
    }
}

// The page's absence shows as the summary's error, for HypaV3's chat models and for DistilBART.
#[tokio::test]
async fn a_summary_without_its_page_fails_the_send_and_a_short_history_needs_no_page() {
    for (id, mode, message, failure) in [
        ("hypav3-summary-success", "hypav3", "[HypaV3] Summarization failed: Error: Local summary host is unavailable.", "hypav3-first-summary-failure"),
        ("supa-summary-success", "supa", "SupaMemory: Summarizer: Error: Local summary host is unavailable.", "supa-completions-summary-failure"),
    ] {
        let (base, entry, _) = recorded(id);
        let (.., failed) = recorded(failure);
        for due in [true, false] {
            let server = serve(if due { Vec::new() } else { vec![response(&entry["steps"][1])] }).await;
            let mut root = database(&base, &entry, &server.origin);
            if mode == "hypav3" { root["hypaV3Presets"][0]["settings"]["summarizationModel"] = json!(LOCAL_CHAT_MODEL); }
            else { root["supaModelType"] = json!("distilbart"); }
            if !due { root["botPresets"][0]["maxContext"] = base["preset"]["maxContext"].clone(); }
            let mut harness = setup_database(root);
            let before = harness.conversation();
            let ticket = harness.reserve();
            match harness.prepare(&ticket).await.unwrap() {
                ReadyPreparation::Failed { error, status } if due => {
                    assert_eq!((error, status.phase), (PreparationError::Memory(message.into()), Phase::Failed), "{id}");
                    let after = harness.conversation();
                    assert_eq!(memory(&after), failed["afterReloadStored"], "{id}");
                    assert_eq!(after["message"], before["message"], "{id}");
                }
                ReadyPreparation::Ready(ready) if !due => assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed, "{id}"),
                other => panic!("{id} due {due}: {other:?}"),
            }
        }
    }
}

// The settings are accepted at reservation. The run shows what TypeScript's memory policy cannot do and stores nothing.
#[tokio::test]
async fn a_search_without_a_model_and_a_missing_preset_show_their_error() {
    let lost = "Local embedding host is unavailable.";
    let unknown = "Unsupported embedding model.";
    for (id, field, value, message) in [
        ("hypav3-remote-similarity-picks-middle", "hypaModel", json!("MiniLM"), format!("[HypaV3] Similarity search failed: Error: {lost}")),
        ("hypav3-remote-similarity-picks-middle", "hypaModel", json!("nomicGPU2"), format!("[HypaV3] Similarity search failed: Error: {unknown}")),
        ("hanurai-remote-embedding", "hypaModel", json!("MiniLM"), lost.into()),
        ("hanurai-remote-embedding", "hypaModel", json!("nomicGPU2"), unknown.into()),
        ("hypav3-summary-success", "hypaV3PresetId", json!(7), "Preset not found. Please select a valid preset.".into()),
    ] {
        let (base, entry, _) = recorded(id);
        let server = serve(Vec::new()).await;
        let mut root = database(&base, &entry, &server.origin);
        root[field] = value.clone();
        verify_run_failure(&server, setup_database(root), &message, &format!("{id} {value}")).await;
    }
}

/// The recorded cache keys as they are for the service at `origin`. A key names the URL of its service.
fn recorded_vectors(entry: &Value, result: &Value, origin: &str) -> Value {
    use sha2::{Digest, Sha256};
    let service = &entry["root"]["hypaCustomSettings"];
    let (model, recorded_url) = (service["model"].as_str().unwrap(), service["url"].as_str().unwrap());
    let key = |text: &str, url: &str| json!(hex::encode(Sha256::digest(format!("hypa-v2\0{text}\0custom:{model}\0{url}\x001\0"))));
    let recorded = result["embeddingCache"].as_array().unwrap();
    let mut texts: Vec<String> = result["trace"].as_array().unwrap().iter().filter(|step| step["phase"] == "embedding")
        .flat_map(|step| serde_json::from_str::<Value>(step["body"].as_str().unwrap()).unwrap()["input"].as_array().unwrap().clone())
        .map(|text| text.as_str().unwrap().to_owned()).collect();
    texts.sort();
    texts.dedup();
    texts.retain(|text| recorded.contains(&key(text, recorded_url)));
    assert_eq!(texts.len(), recorded.len(), "every recorded vector belongs to a sent text");
    let mut keys: Vec<_> = texts.iter().map(|text| key(text, &format!("{origin}/v1"))).collect();
    keys.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    json!(keys)
}

fn saved_vectors(harness: &Harness) -> Value {
    let store = PersistentStore::open(harness.directory.path()).unwrap();
    let mut keys = store.device_store().unwrap().connection()
        .prepare("SELECT cache_key FROM hypa_embeddings ORDER BY cache_key").unwrap();
    json!(keys.query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap())
}

fn hypa_progress(harness: &mut Harness) -> tokio::sync::mpsc::UnboundedReceiver<Option<HypaProgress>> {
    let (sender, updates) = mpsc_unbounded();
    harness.host = harness.host.clone().with_hypa_progress(Arc::new(move |event| { let _ = sender.send(event); }));
    updates
}

fn drained<T>(updates: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> Vec<T> {
    std::iter::from_fn(|| updates.try_recv().ok()).collect()
}

#[tokio::test]
async fn experimental_hypa_v3_searches_a_remote_service_and_reuses_every_vector() {
    use HypaProgress::{Similarity, Summary};
    for (id, progress) in [
        ("hypav3-experimental-remote-ranked", vec![Some(Similarity(1)), Some(Similarity(0)), Some(Similarity(0)), None]),
        ("hypav3-experimental-remote-after-summary", vec![Some(Summary(0)), Some(Similarity(0)), Some(Similarity(0)), None]),
    ] {
        let (base, entry, result) = recorded(id);
        let (steps, trace) = (entry["steps"].as_array().unwrap(), result["trace"].as_array().unwrap());
        let main = steps.len() - 1;
        // A second chat with the same history finds every document and query in the cache.
        let second = steps.iter().filter(|step| step["phase"] == "summary").chain(&steps[main..]);
        let server = serve(steps.iter().chain(second).map(response).collect()).await;
        let mut harness = setup_database(hanurai_database(&base, &entry, &server.origin));
        let mut updates = hypa_progress(&mut harness);
        for chat in ["conversation", "warm"] {
            let start = server.requests().len();
            let ticket = harness.reserve_in(chat);
            let ReadyPreparation::Ready(ready) = harness.prepare(&ticket).await.unwrap() else { panic!("{id} {chat}: not ready") };
            assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed, "{id} {chat}");
            let sent = server.requests().split_off(start);
            if chat == "conversation" {
                assert_eq!(drained(&mut updates), progress, "{id}");
                verify_requests(&sent, trace, steps, id);
            } else {
                let kept = |rows: &[Value]| rows.iter().filter(|row| row["phase"] != "embedding").cloned().collect::<Vec<_>>();
                verify_requests(&sent, &kept(trace), &kept(steps), id);
            }
            assert_eq!(memory(&stored_conversation(&harness.store, chat)), result["afterReloadStored"], "{id} {chat}");
            assert_eq!(saved_vectors(&harness), recorded_vectors(&entry, &result, &server.origin), "{id} {chat}");
        }
    }
}

#[tokio::test]
async fn experimental_hypa_v3_keeps_its_summary_and_documents_when_a_remote_search_ends() {
    for id in ["hypav3-experimental-remote-query-failure", "hypav3-experimental-remote-stop"] {
        let (base, entry, result) = recorded(id);
        let steps = entry["steps"].as_array().unwrap();
        let stops = entry["expected"] == "aborted";
        let server = serve(steps.iter().map(|step| if step["abort"] == true { Reply::HoldHeaders } else { response(step) }).collect()).await;
        let mut harness = setup_database(hanurai_database(&base, &entry, &server.origin));
        let ticket = harness.reserve();
        let preparing = harness.preparing(&ticket);
        if stops {
            while server.requests().len() < steps.len() { server.seen().await; }
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        match prepared(preparing).await.unwrap() {
            ReadyPreparation::Failed { error, status } if !stops => {
                assert_eq!(error, PreparationError::Memory(result["alerts"][0].as_str().unwrap().into()), "{id}");
                assert_eq!(status.phase, Phase::Failed, "{id}");
            }
            ReadyPreparation::Existing(status) if stops => assert_eq!(status.phase, Phase::Cancelled, "{id}"),
            other => panic!("{id}: {other:?}"),
        }
        verify_requests(&server.requests(), result["trace"].as_array().unwrap(), steps, id);
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None, "{id}");
        assert_eq!(memory(&harness.conversation()), result["afterReloadStored"], "{id}");
        assert_eq!(saved_vectors(&harness), recorded_vectors(&entry, &result, &server.origin), "{id}");
    }
}

// A minute's first embedding requests go at once. The next one waits, and a Stop ends that wait.
#[tokio::test]
async fn experimental_hypa_v3_limits_the_embedding_requests_of_a_minute() {
    use crate::native_generation::preparation_owner::tests::gate_service_step;
    use tokio::time;
    let (base, entry, result) = recorded("hypav3-experimental-remote-ranked");
    let (steps, trace) = (entry["steps"].as_array().unwrap(), result["trace"].as_array().unwrap());
    for stops in [false, true] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![response(&steps[0]), gated(&release, response(&steps[1])), response(&steps[2]), response(&steps[3])]).await;
        let mut root = hanurai_database(&base, &entry, &server.origin);
        root["hypaV3Presets"][0]["settings"]["embeddingRequestsPerMinute"] = json!(2);
        let mut harness = setup_database(root);
        let mut updates = hypa_progress(&mut harness);
        let ticket = harness.reserve();
        let task = harness.preparing(&ticket);
        while server.requests().len() < 2 { server.seen().await; }
        let (_, control) = preparation_observer(&harness, &ticket);
        let (_gate, resumed, proceed) = gate_service_step(&control, 0, true);
        release.notify_one();
        resumed.await.unwrap();
        // Only the wait between requests runs on the virtual clock.
        time::pause();
        proceed.send(()).unwrap();
        assert_eq!(drained(&mut updates), [Some(HypaProgress::Similarity(1)), Some(HypaProgress::Similarity(0))]);
        assert!(time::timeout(Duration::from_secs(30), updates.recv()).await.is_err(), "the third request left in the same minute");
        assert_eq!(server.requests().len(), 2);
        if stops { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        let next = time::timeout(Duration::from_secs(35), updates.recv()).await.unwrap();
        assert_eq!(next, Some((!stops).then_some(HypaProgress::Similarity(0))));
        time::resume();
        match prepared(task).await.unwrap() {
            ReadyPreparation::Ready(ready) if !stops => {
                assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
                verify_requests(&server.requests(), trace, steps, "limited");
            }
            ReadyPreparation::Existing(status) if stops => {
                assert_eq!(status.phase, Phase::Cancelled);
                assert_eq!(server.requests().len(), 2, "a stopped wait sends nothing");
            }
            other => panic!("stops {stops}: {other:?}"),
        }
    }
}

// The page's queue throws for these limits. The send shows that error and keeps a summary it already received.
#[tokio::test]
async fn experimental_hypa_v3_shows_limits_that_allow_no_task() {
    let id = "hypav3-experimental-remote-after-summary";
    let (base, entry, result) = recorded(id);
    let summaries = &result["afterReloadStored"]["hypaV3Data"]["value"]["summaries"];
    for (rate, concurrent, requests) in [
        ("summarizationRequestsPerMinute", "summarizationMaxConcurrent", 0),
        ("embeddingRequestsPerMinute", "embeddingMaxConcurrent", 1),
    ] {
        let server = serve(vec![response(&entry["steps"][0])]).await;
        let mut root = hanurai_database(&base, &entry, &server.origin);
        let settings = &mut root["hypaV3Presets"][0]["settings"];
        settings[rate] = json!(1);
        settings[concurrent] = json!(2);
        let mut harness = setup_database(root);
        let mut expected = harness.conversation();
        if requests == 1 { expected["hypaV3Data"] = json!({ "summaries": summaries }); }
        let ticket = harness.reserve();
        let ReadyPreparation::Failed { error, status } = harness.prepare(&ticket).await.unwrap() else { panic!("{rate}: not shown") };
        assert_eq!(error, PreparationError::Memory("[HypaV3] maxConcurrentTasks must be less than tasksPerMinute".into()), "{rate}");
        assert_eq!(status.phase, Phase::Failed, "{rate}");
        assert_eq!(server.requests().len(), requests, "{rate}");
        assert_eq!(harness.conversation(), expected, "{rate}");
    }
}

/// A recorded send held where its first summary has arrived and the conversation does not hold it yet.
struct Summarized {
    harness: Harness,
    ticket: Ticket,
    server: loopback::Server,
    task: Option<tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>>>,
    proceed: mpsc::Sender<()>,
    /// The conversation once it holds that summary as TypeScript stores it.
    expected: Value,
}

async fn summarized(id: &str, fields: &[&str]) -> Summarized {
    use crate::native_generation::preparation_owner::tests::gate_service_step;
    let (base, entry, result) = recorded(id);
    let step = &entry["steps"][0];
    assert_eq!(step["phase"], "summary", "{id}");
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, response(step))]).await;
    let mut harness = setup_database(hanurai_database(&base, &entry, &server.origin));
    let ticket = harness.reserve();
    let task = harness.preparing(&ticket);
    server.seen().await;
    let (_, control) = preparation_observer(&harness, &ticket);
    let (_gate, accepted, proceed) = gate_service_step(&control, 0, true);
    release.notify_one();
    accepted.await.unwrap();
    let mut expected = harness.conversation();
    for field in fields {
        let stored = &result["afterReloadStored"][*field]["value"];
        assert!(!stored.is_null(), "{id}: {field}");
        expected[*field] = stored.clone();
    }
    assert_ne!(expected, harness.conversation(), "{id}");
    Summarized { harness, ticket, server, task: Some(task), proceed, expected }
}

impl Summarized {
    async fn ended(&mut self) -> service::PreparationServiceResult<ReadyPreparation> {
        self.proceed.send(()).unwrap();
        prepared(self.task.take().unwrap()).await
    }

    fn cancel(&mut self) { service::cancel_generation_for(&mut self.harness.store, &self.ticket, CancelReason::Authority).unwrap(); }

    /// Ends the driver before it can settle its preparation.
    async fn abandon(&mut self) {
        let (alive, _) = preparation_observer(&self.harness, &self.ticket);
        self.task.take().unwrap().abort();
        self.proceed.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while alive.strong_count() != 0 { tokio::time::sleep(Duration::from_millis(1)).await; }
        }).await.expect("the preparation kept running");
    }

    /// One request was paid for and none followed it.
    fn assert_stored(&self, case: &str) {
        let reopened = PersistentStore::open(self.harness.directory.path()).unwrap();
        assert_eq!(stored_conversation(&reopened, "conversation"), self.expected, "{case}");
        assert_eq!(self.server.requests().len(), 1, "{case}");
        assert_eq!(self.harness.evidence(&self.ticket).dispatch, DispatchState::None, "{case}");
    }
}

// TypeScript loses these summaries with its page. The request that made them was already paid for.
#[tokio::test]
async fn a_hard_cancel_stores_the_summaries_that_already_arrived() {
    for (id, fields) in [
        ("hypav3-partial-summary-retained", &["hypaV3Data"][..]),
        ("hypav3-experimental-partial-summary", &["hypaV3Data"]),
        ("hypav2-remote-embedding", &["hypaV2Data"]),
        ("supa-summary-success", &["supaMemoryData", "lastMemory"]),
    ] {
        let mut run = summarized(id, fields).await;
        let revision = run.harness.store.revision().unwrap();
        run.cancel();
        let ended = run.ended().await.unwrap();
        assert!(matches!(&ended, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled), "{id}: {ended:?}");
        run.assert_stored(id);
        assert_eq!(run.harness.store.revision().unwrap(), revision + 1, "{id}: one write");
    }
}

// What the person or another device stored since the run read it stays, and a chat that is gone stays gone. A paid
// summary joins the newer record while its messages have none there.
#[tokio::test]
async fn a_kept_summary_never_replaces_a_newer_record_or_a_deleted_chat() {
    for case in ["record", "covered", "chat"] {
        let mut run = summarized("hypav3-partial-summary-retained", &["hypaV3Data"]).await;
        let made = run.expected["hypaV3Data"]["summaries"].as_array().unwrap().clone();
        let known = run.harness.conversation()["hypaV3Data"]["summaries"].as_array().cloned().unwrap_or_default();
        let paid: Vec<Value> = made.into_iter().filter(|summary| !known.contains(summary)).collect();
        assert!(!paid.is_empty());
        let memos = if case == "covered" { paid.iter().flat_map(|summary| summary["chatMemos"].as_array().unwrap().clone()).collect() } else { Vec::new() };
        let newer = json!({"summaries":[{"text":"Written by hand.","chatMemos":memos,"isImportant":true}]});
        run.harness.commit(if case != "chat" {
            WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "hypaV3Data"]).unwrap(), value: newer.clone() }]), ..Default::default() }
        } else {
            WorkingSetCommit { conversations: Some(vec![ConversationMutation::Delete {
                character_id: "character".into(), conversation_id: "conversation".into() }]), ..Default::default() }
        });
        let revision = run.harness.store.revision().unwrap();
        run.cancel();
        let ReadyPreparation::Existing(status) = run.ended().await.unwrap() else { panic!("{case}") };
        assert_eq!(run.harness.store.revision().unwrap(), revision + i64::from(case == "record"), "{case}");
        if case != "chat" {
            assert_eq!(status.phase, Phase::Cancelled);
            run.expected["hypaV3Data"] = newer;
            if case == "record" { run.expected["hypaV3Data"]["summaries"].as_array_mut().unwrap().extend(paid); }
            run.assert_stored(case);
        } else {
            assert_eq!(status.phase, Phase::Stale);
            assert!(run.harness.store.read_conversation("character", "conversation", None).unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn a_summary_and_its_send_outlive_an_edit() {
    let mut run = summarized("supa-summary-success", &["supaMemoryData", "lastMemory"]).await;
    edit_first_message(&mut run.harness.store, "Edited during the summary.");
    run.expected["message"][0]["data"] = json!("Edited during the summary.");
    let ended = run.ended().await.unwrap();
    assert!(matches!(&ended, ReadyPreparation::Ready(_)), "{ended:?}");
    run.assert_stored("edit");
}

// The write follows a receive, a driver that is gone and a restart, and happens once.
#[tokio::test]
async fn a_kept_summary_is_stored_once_after_a_receive_another_writer_a_lost_driver_or_a_restart() {
    for case in ["receive", "writer", "driver", "restart"] {
        let mut run = summarized("hypav3-partial-summary-retained", &["hypaV3Data"]).await;
        let before = run.harness.conversation();
        let ticket = run.ticket.clone();
        match case {
            "receive" => {
                let receive = begin_receive(&mut run.harness.store);
                run.cancel();
                run.ended().await.unwrap_err();
                assert!(matches!(service::resolve_owner(&mut run.harness.store, &ticket), Err(StoreError::CommitBusy)));
                assert_eq!(run.harness.conversation(), before, "nothing is written during the receive");
                finish_receive(&run.harness.store, &receive);
            }
            "writer" => {
                for store in [&run.harness.store, &*run.harness.access.store.lock().unwrap()] { store.set_writer_wait(Duration::from_millis(20)); }
                let (free, held) = hold_store(&run.harness.store, "library");
                run.cancel();
                run.ended().await.unwrap_err();
                assert!(service::resolve_owner(&mut run.harness.store, &ticket).unwrap_err().is_busy());
                assert_eq!(run.harness.conversation(), before, "nothing is written beside the other writer");
                free.send(()).unwrap();
                held.join().unwrap();
            }
            "driver" => run.abandon().await,
            _ => {
                run.abandon().await;
                let store = &mut run.harness.store;
                store.device_store().unwrap().connection().execute_batch(&format!(
                    "CREATE TEMP TRIGGER lost_memory_ack BEFORE UPDATE ON device_settings
                     WHEN OLD.key='{JOURNAL_KEY}' AND json_type(OLD.value,'$.journal.records.\"{0}\".attempt')='object'
                         AND json_type(NEW.value,'$.journal.records.\"{0}\".attempt')='null'
                     BEGIN SELECT RAISE(ABORT,'synthetic lost memory acknowledgement'); END;", ticket.sequence.0)).unwrap();
                service::resolve_owner(store, &ticket).unwrap_err();
                store.device_store().unwrap().connection().execute_batch("DROP TRIGGER lost_memory_ack").unwrap();
                assert_eq!(run.harness.conversation(), run.expected, "the receipt precedes its acknowledgement");
            }
        }
        let revision = run.harness.store.revision().unwrap();
        let status = if case == "restart" {
            restart_owner(&run.harness.store, &ticket);
            run.harness.store.generation_recover(&ticket).unwrap()
        } else { service::resolve_owner(&mut run.harness.store, &ticket).unwrap() };
        assert_eq!(status.phase, if matches!(case, "receive" | "writer") { Phase::Cancelled } else { Phase::Interrupted }, "{case}");
        if case != "restart" { assert_eq!(service::resolve_owner(&mut run.harness.store, &ticket).unwrap().phase, status.phase, "{case}"); }
        assert_eq!(run.harness.store.revision().unwrap(), revision + i64::from(case != "restart"), "{case}");
        run.assert_stored(case);
    }
}

const CONCURRENT: &str = "hypav3-experimental-concurrent-summaries";

/// A send of four summaries, one for each message, whose answers wait for the test.
struct Concurrent {
    harness: Harness,
    ticket: Ticket,
    server: loopback::Server,
    answers: Vec<Arc<Notify>>,
    updates: tokio::sync::mpsc::UnboundedReceiver<Option<HypaProgress>>,
    task: tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>>,
    result: Value,
}

async fn concurrent(limit: u32, failed: Option<usize>, stage: Option<owner::StageSummaries>, rate: Option<u32>) -> Concurrent {
    let (base, mut entry, result) = recorded(CONCURRENT);
    let settings = &mut entry["root"]["hypaV3Presets"][0]["settings"];
    settings["summarizationMaxConcurrent"] = json!(limit);
    if let Some(rate) = rate { settings["summarizationRequestsPerMinute"] = json!(rate); }
    if let Some(index) = failed {
        entry["steps"][index] = json!({"phase":"summary", "status":503, "error":"Synthetic summary failure."});
    }
    let answers: Vec<Arc<Notify>> = (0..4).map(|_| Arc::default()).collect();
    let (steps, held, sent) = (entry["steps"].clone(), answers.clone(), result.clone());
    // Connections that open together arrive in any order.
    let route: Arc<dyn Fn(&loopback::Request) -> Option<Reply> + Send + Sync> = Arc::new(move |request| {
        let index = recorded_request(&sent, request);
        let reply = response(&steps[index]);
        Some(match held.get(index) { Some(answer) => gated(answer, reply), None => reply })
    });
    let server = serve((0..5).map(|_| Reply::Route(route.clone())).collect()).await;
    let mut harness = setup_database(database(&base, &entry, &server.origin));
    // `stage` takes the place of the store, which keeps the requests of a chat with unread fields itself.
    if stage.is_some() { harness.hold_history(); }
    harness.host.stage_summaries = stage;
    let updates = hypa_progress(&mut harness);
    let ticket = harness.reserve();
    let task = harness.preparing(&ticket);
    Concurrent { harness, ticket, server, answers, updates, task, result }
}

fn recorded_request(result: &Value, request: &loopback::Request) -> usize {
    result["trace"].as_array().unwrap().iter().position(|step| step["body"].as_str().unwrap().as_bytes() == request.body)
        .unwrap_or_else(|| panic!("unrecorded request {}", String::from_utf8_lossy(&request.body)))
}

impl Concurrent {
    /// Waits until this many of the recorded requests were sent.
    async fn sent(&self, count: usize) {
        while self.server.requests().len() < count { self.server.seen().await; }
        let mut sent: Vec<_> = self.server.requests().iter().map(|request| recorded_request(&self.result, request)).collect();
        sent.sort_unstable();
        assert_eq!(sent, (0..count).collect::<Vec<_>>());
    }

    fn answer(&self, summary: usize) { self.answers[summary].notify_one(); }

    /// The stored conversation holds the first `count` summaries and no trace of the others.
    fn assert_stored(&self, count: usize) {
        let mut expected = self.result["before"].clone();
        let summaries = &self.result["afterReloadStored"]["hypaV3Data"]["value"]["summaries"].as_array().unwrap()[..count];
        expected["hypaV3Data"] = json!({"present":true, "value":{"summaries":summaries}});
        let reopened = PersistentStore::open(self.harness.directory.path()).unwrap();
        assert_eq!(memory(&stored_conversation(&reopened, "conversation")), expected);
        assert_eq!(self.harness.evidence(&self.ticket).dispatch, DispatchState::None);
    }
}

#[tokio::test]
async fn concurrent_hypa_v3_summaries_stay_within_their_limit_and_are_stored_in_order() {
    compare_concurrent(None).await;
    compare_concurrent(Some(staged_summaries::<4>)).await;
}

async fn compare_concurrent(stage: Option<owner::StageSummaries>) {
    use HypaProgress::Summary;
    let mut run = concurrent(2, None, stage, None).await;
    let before = run.harness.conversation();
    run.sent(2).await;
    assert_eq!(drained(&mut run.updates), [Some(Summary(3)), Some(Summary(2))], "two are open");
    // The queue moves on while the first answer is missing.
    run.answer(1);
    run.sent(3).await;
    assert_eq!(drained(&mut run.updates), [Some(Summary(1))]);
    run.answer(2);
    run.sent(4).await;
    assert_eq!(drained(&mut run.updates), [Some(Summary(0))]);
    run.answer(3);
    assert_eq!(run.harness.conversation(), before);
    run.answer(0);
    let ReadyPreparation::Ready(ready) = prepared(run.task).await.unwrap() else { panic!("not ready") };
    assert_eq!(drained(&mut run.updates), [None]);
    assert_eq!(phase(&finish(run.harness.execute(ready)).await), Phase::Completed);
    let main = run.server.requests().pop().unwrap();
    assert_eq!(recorded_request(&run.result, &main), 4, "the prompt holds the summaries in order");
    assert_eq!(run.server.requests().len(), 5);
    assert_eq!(memory(&run.harness.conversation()), run.result["afterReloadStored"]);
}

// TypeScript waits for the open requests, then stores the summaries before the failed one.
#[tokio::test]
async fn a_failed_concurrent_summary_starts_no_other_and_keeps_the_ones_before_it() {
    use HypaProgress::Summary;
    let mut run = concurrent(3, Some(1), None, None).await;
    run.sent(3).await;
    assert_eq!(drained(&mut run.updates), [Some(Summary(3)), Some(Summary(2)), Some(Summary(1))]);
    run.answer(1);
    let cleared = tokio::time::timeout(Duration::from_secs(20), run.updates.recv()).await.expect("the queue was not cleared");
    assert_eq!(cleared, Some(Some(Summary(0))));
    run.answer(0);
    run.answer(2);
    let ended = (&mut run.task).await.unwrap().unwrap();
    let ReadyPreparation::Failed { error, status } = ended else { panic!("{ended:?}") };
    assert_eq!(error, PreparationError::Memory("[HypaV3] Summarization failed: ResponseError: Synthetic summary failure.".into()));
    assert_eq!(status.phase, Phase::Failed);
    run.sent(3).await;
    run.assert_stored(1);
}

#[tokio::test]
async fn unreadable_staged_summary_drains_the_paid_prefix_without_replaying_it() {
    use HypaProgress::Summary;
    let mut run = concurrent(2, None, Some(staged_summaries::<2>), None).await;
    run.sent(2).await;
    assert_eq!(drained(&mut run.updates), [Some(Summary(3)), Some(Summary(2))]);
    run.answer(1);
    // The next launch cannot read its request. The first answer is still outstanding.
    let cleared = tokio::time::timeout(Duration::from_secs(20), run.updates.recv()).await.expect("the queue was not cleared");
    assert_eq!(cleared, Some(Some(Summary(0))));
    run.answer(0);
    let ended = (&mut run.task).await.unwrap().unwrap();
    let ReadyPreparation::Failed { error, status } = ended else { panic!("{ended:?}") };
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(error, PreparationError::Memory("[HypaV3] Summarization failed: Error: Could not read a prepared summary request.".into()));
    assert_eq!(drained(&mut run.updates), [None]);
    run.assert_stored(2);
    let ReadyPreparation::Existing(duplicate) = run.harness.prepare(&run.ticket).await.unwrap() else { panic!("summary replayed") };
    assert_eq!(duplicate.phase, Phase::Failed);
    run.sent(2).await;
    run.assert_stored(2);
}

#[tokio::test]
async fn a_staged_summary_waiting_for_its_rate_slot_can_be_stopped() {
    use crate::native_generation::preparation_owner::tests::gate_service_step;
    use HypaProgress::Summary;
    use tokio::time;

    let mut run = concurrent(2, None, Some(staged_summaries::<4>), Some(2)).await;
    run.sent(2).await;
    assert_eq!(drained(&mut run.updates), [Some(Summary(3)), Some(Summary(2))]);
    let (_, control) = preparation_observer(&run.harness, &run.ticket);
    let (_gate, resumed, proceed) = gate_service_step(&control, 1, true);
    run.answer(1);
    run.answer(0);
    time::timeout(Duration::from_secs(20), resumed).await.expect("both summaries should finish").unwrap();
    time::pause();
    proceed.send(()).unwrap();
    assert!(time::timeout(Duration::from_secs(30), run.updates.recv()).await.is_err(), "third summary started before its rate slot");
    assert_eq!(service::cancel_generation(&mut run.harness.store, &run.ticket).unwrap().phase, Phase::Running);
    time::resume();
    let ended = time::timeout(Duration::from_secs(20), &mut run.task).await.unwrap().unwrap().unwrap();
    assert!(matches!(&ended, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled), "{ended:?}");
    assert_eq!(drained(&mut run.updates), [Some(Summary(0)), None]);
    run.sent(2).await;
    run.assert_stored(2);
}

#[tokio::test]
async fn a_stop_between_concurrent_summaries_sends_no_other_and_keeps_the_answered_one() {
    for reason in [CancelReason::User, CancelReason::Authority] {
        let mut run = concurrent(2, None, None, None).await;
        run.sent(2).await;
        run.answer(0);
        // The third request follows the first answer.
        run.sent(3).await;
        service::cancel_generation_for(&mut run.harness.store, &run.ticket, reason).unwrap();
        let ended = (&mut run.task).await.unwrap().unwrap();
        assert!(matches!(&ended, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled), "{reason:?}: {ended:?}");
        run.sent(3).await;
        run.assert_stored(1);
    }
}

// The page serves one call at a time, so open requests share it call by call.
#[tokio::test]
async fn concurrent_plugin_summaries_take_turns_on_the_page() {
    let (base, entry, result) = recorded(CONCURRENT);
    let server = serve(Vec::new()).await;
    let mut root = database(&base, &entry, &server.origin);
    root["botPresets"][0]["subModel"] = json!("pluginmodel:::synthetic");
    let mut harness = setup_database(root);
    let ticket = reserve_plugins(&mut harness, crate::native_generation::aux_request::tests::plugin_capture("provider"));
    let port = Arc::<HostPort>::default();
    let task = preparing_plugins(&harness, &ticket, &port);
    let consumer = uuid::Uuid::new_v4();
    let mut calls = Vec::new();
    for _ in 0..12 {
        let offered = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = offered else { panic!("after {calls:?}: {offered:?}") };
        let call = &serde_json::to_value(&offered).unwrap()["call"];
        let shown = call.to_string();
        let summary = (0..4).find(|index| shown.contains(&format!("Turn {}.", index + 1))
            || shown.contains(entry["steps"][*index]["content"].as_str().unwrap())).expect("a summary call");
        let kind = call["kind"].as_str().unwrap();
        let value = match kind {
            "replacerBeforeRequest" => call["messages"].clone(),
            "provider" => json!({"kind":"success", "value":entry["steps"][summary]["content"]}),
            "replacerAfterRequest" => call["text"].clone(),
            other => panic!("{other}"),
        };
        calls.push((kind.to_owned(), summary));
        let part = serde_json::from_value(json!({"id":id, "index":0, "last":true, "text":json!({"ok":true, "value":value}).to_string()})).unwrap();
        port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    }
    assert_eq!(calls[..2], [("replacerBeforeRequest".to_owned(), 0), ("replacerBeforeRequest".to_owned(), 1)], "two are open: {calls:?}");
    for summary in 0..4 {
        let own: Vec<_> = calls.iter().filter(|(_, index)| *index == summary).map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(own, ["replacerBeforeRequest", "provider", "replacerAfterRequest"]);
    }
    assert!(matches!(prepared(task).await.unwrap(), ReadyPreparation::Ready(_)));
    assert_eq!(memory(&harness.conversation()), result["afterReloadStored"]);
}
